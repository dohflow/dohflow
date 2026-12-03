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
//! without reading freed memory. The guard is therefore the `ZeroizeOnDrop` bound: it compiles only
//! with the feature on (losing it everywhere is a compile error here; personal-cfo-7ie.22 showed the
//! bound failing to compile with the feature off in a standalone crate, because `hpke` supplies it in
//! this workspace). `needs_drop` is only a sanity check that these types have a `Drop` at all; it is
//! NOT evidence of scrubbing, because `x25519-dalek` 3 implements `Drop` unconditionally, so it is
//! true with the feature off too. The 2.x test that called `zeroize()` on a static secret and
//! compared the result was retired with the `Zeroize` impl.

use std::mem::needs_drop;

fn assert_zeroize_on_drop<T: zeroize::ZeroizeOnDrop>() {}

#[test]
fn the_x25519_private_scalar_and_shared_secret_are_zeroized_on_drop() {
    // The guard: a compile-time bound that exists only with the `zeroize` feature on.
    assert_zeroize_on_drop::<x25519_dalek::StaticSecret>();
    assert_zeroize_on_drop::<x25519_dalek::SharedSecret>();
}

#[test]
fn the_x25519_secrets_have_a_drop_impl_at_all() {
    // Sanity only (see the header): true with the feature off as well, so this guards nothing alone.
    assert!(needs_drop::<x25519_dalek::StaticSecret>());
    assert!(needs_drop::<x25519_dalek::SharedSecret>());
}
