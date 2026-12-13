//! How members talk to each other: openraft's three calls over HTTP, JSON, with the member token.
//! And what a member says about it: a peer that stops answering is one line, a peer still not
//! answering one line a minute, a peer answering again one line, each with what was sent.

use super::events::Events;
use super::types::{Node, NodeId, TypeConfig};
use openraft::error::{
	InstallSnapshotError, NetworkError, PayloadTooLarge, RPCError, RaftError, RemoteError,
	Unreachable,
};
use openraft::network::{RPCOption, RaftNetwork, RaftNetworkFactory};
use openraft::raft::{
	AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest, InstallSnapshotResponse,
	VoteRequest, VoteResponse,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often a peer that is still not answering is mentioned again.
const STILL_FAILING_EVERY: Duration = Duration::from_secs(60);

/// Each peer's calls, failing or not, shared by every client openraft makes for it. openraft
/// itself reports each failed call, several a second while a peer is down, so its replication
/// log is left out (main.rs) and this says it once.
#[derive(Clone)]
pub struct Health {
	events: Events,
	peers: Arc<Mutex<BTreeMap<NodeId, Failing>>>,
}

struct Failing {
	since: Instant,
	/// Failed calls since the last line about this peer.
	failed: u64,
	said: Instant,
}

impl Health {
	pub fn new(events: Events) -> Self {
		Health {
			events,
			peers: Arc::new(Mutex::new(BTreeMap::new())),
		}
	}

	fn failed(&self, target: NodeId, what: &str) {
		let now = Instant::now();
		let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
		match peers.get_mut(&target) {
			None => {
				peers.insert(
					target,
					Failing {
						since: now,
						failed: 0,
						said: now,
					},
				);
				drop(peers);
				self.events
					.note("peer", format!("member {target} stopped answering: {what}"));
			}
			Some(failing) => {
				failing.failed += 1;
				if now.duration_since(failing.said) >= STILL_FAILING_EVERY {
					let line = format!(
						"member {target} not answering for {}s, {} more calls failed, the last: {what}",
						now.duration_since(failing.since).as_secs(),
						failing.failed
					);
					failing.failed = 0;
					failing.said = now;
					drop(peers);
					self.events.note("peer", line);
				}
			}
		}
	}

	fn answered(&self, target: NodeId) {
		let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(failing) = peers.remove(&target) {
			drop(peers);
			self.events.note(
				"peer",
				format!(
					"member {target} answering again after {}s",
					failing.since.elapsed().as_secs()
				),
			);
		}
	}
}

/// A call openraft gave up on: its own timeout drops the call, so no error ever reaches `call`,
/// and this notices the drop. That is how an append too large for its time showed (2026-12-12).
struct Pending<'a> {
	health: &'a Health,
	target: NodeId,
	what: &'a str,
	started: Instant,
	settled: bool,
}

impl Drop for Pending<'_> {
	fn drop(&mut self) {
		if !self.settled {
			self.health.failed(
				self.target,
				&format!(
					"{} given up after {} ms without an answer",
					self.what,
					self.started.elapsed().as_millis()
				),
			);
		}
	}
}

#[derive(Clone)]
pub struct Network {
	pub client: reqwest::Client,
	pub token: String,
	pub health: Health,
}

impl RaftNetworkFactory<TypeConfig> for Network {
	type Network = Peer;

	async fn new_client(&mut self, target: NodeId, node: &Node) -> Self::Network {
		Peer {
			target,
			address: node.addr.clone(),
			client: self.client.clone(),
			token: self.token.clone(),
			health: self.health.clone(),
		}
	}
}

pub struct Peer {
	target: NodeId,
	address: String,
	client: reqwest::Client,
	token: String,
	health: Health,
}

impl Peer {
	// The error type is openraft's, fixed by the trait this serves.
	#[allow(clippy::result_large_err)]
	async fn call<Req, Resp, E>(
		&self,
		path: &str,
		request: &Req,
		count: Option<usize>,
		option: &RPCOption,
	) -> Result<Resp, RPCError<NodeId, Node, RaftError<NodeId, E>>>
	where
		Req: Serialize,
		Resp: DeserializeOwned,
		E: std::error::Error + DeserializeOwned,
	{
		let body =
			serde_json::to_vec(request).map_err(|e| RPCError::Network(NetworkError::new(&e)))?;
		let what = match count {
			Some(n) => format!("{path} of {n} entries, {} bytes", body.len()),
			None => format!("{path}, {} bytes", body.len()),
		};
		let mut pending = Pending {
			health: &self.health,
			target: self.target,
			what: &what,
			started: Instant::now(),
			settled: false,
		};
		let answer = self.send(path, body, option).await;
		pending.settled = true;
		match &answer {
			Ok(_) | Err(RPCError::RemoteError(_)) => self.health.answered(self.target),
			Err(e) => self.health.failed(self.target, &format!("{what}: {e}")),
		}
		answer
	}

	#[allow(clippy::result_large_err)]
	async fn send<Resp, E>(
		&self,
		path: &str,
		body: Vec<u8>,
		option: &RPCOption,
	) -> Result<Resp, RPCError<NodeId, Node, RaftError<NodeId, E>>>
	where
		Resp: DeserializeOwned,
		E: std::error::Error + DeserializeOwned,
	{
		let response = self
			.client
			.post(format!("{}{path}", self.address))
			.bearer_auth(&self.token)
			.timeout(option.hard_ttl())
			.header(reqwest::header::CONTENT_TYPE, "application/json")
			.body(body)
			.send()
			.await
			.map_err(|e| RPCError::Unreachable(Unreachable::new(&e)))?;
		// Too large for the member: openraft sends fewer entries, where any other error has it
		// send the same request again.
		if path == "/raft/append" && response.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
			return Err(RPCError::PayloadTooLarge(
				PayloadTooLarge::new_entries_hint(1),
			));
		}
		if !response.status().is_success() {
			let status =
				std::io::Error::other(format!("{} answered {}", self.address, response.status()));
			return Err(RPCError::Network(NetworkError::new(&status)));
		}
		let answer: Result<Resp, RaftError<NodeId, E>> = response
			.json()
			.await
			.map_err(|e| RPCError::Network(NetworkError::new(&e)))?;
		answer.map_err(|e| RPCError::RemoteError(RemoteError::new(self.target, e)))
	}
}

impl RaftNetwork<TypeConfig> for Peer {
	async fn append_entries(
		&mut self,
		rpc: AppendEntriesRequest<TypeConfig>,
		option: RPCOption,
	) -> Result<AppendEntriesResponse<NodeId>, RPCError<NodeId, Node, RaftError<NodeId>>> {
		let count = rpc.entries.len();
		self.call("/raft/append", &rpc, Some(count), &option).await
	}

	async fn install_snapshot(
		&mut self,
		rpc: InstallSnapshotRequest<TypeConfig>,
		option: RPCOption,
	) -> Result<
		InstallSnapshotResponse<NodeId>,
		RPCError<NodeId, Node, RaftError<NodeId, InstallSnapshotError>>,
	> {
		self.call("/raft/snapshot", &rpc, None, &option).await
	}

	async fn vote(
		&mut self,
		rpc: VoteRequest<NodeId>,
		option: RPCOption,
	) -> Result<VoteResponse<NodeId>, RPCError<NodeId, Node, RaftError<NodeId>>> {
		self.call("/raft/vote", &rpc, None, &option).await
	}
}
