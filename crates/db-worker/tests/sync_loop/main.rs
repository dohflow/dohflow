//! One step of the Sync cycle (A3-1) for a second device, against the in-memory log in
//! `support/`. The founder and enrollment fixture is the one `sync_two_replica.rs` uses, cut to
//! what these tests need.
//!
//! Not shown here: installing a prepared rebase (tests go on in copies of its files), any
//! acknowledgement, and how a wire answer becomes a `ServiceStop`.

#![allow(dead_code)]

macro_rules! integration_tests {
    ($($item:item)*) => { $($item)* };
}
#[path = "../support/artifacts.rs"]
mod artifacts;
include!("../support/cycle_world.rs");
