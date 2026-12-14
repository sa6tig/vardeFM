//! VardeFM's read-only monitor API: a status answer and a stream of events and waterfall rows.
//!
//! The wire format is version 1. The core messages are described by
//! `docs/api/envelope.schema.json` and `status.schema.json`, the burst and busy messages, all
//! named `Vfm...`, by `docs/api/vardefm-events.schema.json`. A client skips messages it does
//! not know.
//!
//! - [`loopback`]: the only addresses the API may listen on.
//! - [`server`]: `GET /v1/status` and the `/v1/stream` WebSocket.
//! - [`wire`]: the messages, their JSON form and the binary row header.
//! - [`waterfall`]: rows of the received spectrum, ten a second.
//! - [`constellation`]: the payload symbols of each received burst.

pub mod constellation;
pub mod loopback;
pub mod server;
pub mod waterfall;
pub mod wire;

pub use loopback::{LoopbackAddr, NotLoopback};
pub use server::ApiServer;
