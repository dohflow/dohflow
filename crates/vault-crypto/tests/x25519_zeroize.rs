//! The X25519 secrets HPKE builds are scrubbed on drop (personal-cfo-1cltt.2, personal-cfo-7ie.22).
//!
//! `hpke` 0.13 depended on `x25519-dalek` with default features off, which left its `zeroize` feature
//! off, so the recipient's private scalar and the raw Diffie-Hellman result would never have been wiped.
//! The workspace turns the feature on through vault-crypto's own `x25519-dalek` entry (root
//! `Cargo.toml`), by the same device as `aes_zeroize.rs`; `hpke` 0.15.2 enables it too, so that entry is
//! redundant today and is kept as the guard.
//!
//! In `x25519-dalek` 3 these secrets (`StaticSecret`, `SharedSecret`) implement `ZeroizeOnDrop`
//! and have no public `Zeroize`: the scrub happens in `Drop`, which cannot be observed from a test
//! without reading freed memory. So the guard is two checks. The `ZeroizeOnDrop` bound compiles only
//! with the feature on (losing it everywhere is a compile error here; personal-cfo-7ie.22 showed the
//! bound failing to compile with the feature off in a standalone crate, because `hpke` supplies it in
//! this workspace), and `needs_drop` is true only because of the scrubbing `Drop` (these types are plain byte
//! arrays otherwise): a type with no `Drop` cannot scrub itself. The 2.x test that called
//! `zeroize()` on a static secret and compared the result was retired with the `Zeroize` impl.

use std::mem::needs_drop;

fn assert_zeroize_on_drop<T: zeroize::ZeroizeOnDrop>() {}

#[test]
fn the_x25519_private_scalar_and_shared_secret_are_zeroized_on_drop() {
    assert_zeroize_on_drop::<x25519_dalek::StaticSecret>();
    assert_zeroize_on_drop::<x25519_dalek::SharedSecret>();
    assert!(needs_drop::<x25519_dalek::StaticSecret>());
    assert!(needs_drop::<x25519_dalek::SharedSecret>());
}
