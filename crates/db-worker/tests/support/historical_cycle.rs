// Share only the in-memory fixture. The integration tests run in sync_loop.
macro_rules! integration_tests {
    ($($item:item)*) => {};
}
include!("cycle_world.rs");
#[path = "artifact_cycle.rs"]
mod artifact_cycle;
