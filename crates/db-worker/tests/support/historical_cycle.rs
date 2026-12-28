// Share only the in-memory fixture. The integration tests run in sync_loop.
macro_rules! integration_tests {
    ($($item:item)*) => {};
}
use crate::test_artifacts as artifacts;
include!("cycle_world.rs");
#[path = "artifact_cycle.rs"]
mod artifact_cycle;
