//! items.id=1091 (L-5): the password-hash cost bounds as the app has them. The
//! library's own unit tests use a lower floor so they can derive cheaply, so
//! the shipped floor is checked from outside the crate.

use quietrabbit_lib::auth::kdf::{self, AuthError};

#[test]
fn a_cost_below_the_floor_or_above_the_cap_is_refused() {
    let salt = [7u8; kdf::SALT_LEN];
    for (memory_kib, iterations, parallelism) in [
        (1024, 3, 4),
        (19_455, 2, 1),
        (19_456, 1, 1),
        (1_048_577, 3, 4),
        (u32::MAX, 3, 4),
        (65_536, 11, 4),
        (65_536, u32::MAX, 4),
        (65_536, 3, 17),
    ] {
        let got =
            kdf::derive_password_key(b"a password", &salt, memory_kib, iterations, parallelism);
        assert!(
            matches!(got, Err(AuthError::CostOutOfRange)),
            "m={memory_kib} t={iterations} p={parallelism}: {got:?}"
        );
    }
}

/// The cost every account has been written with, and the floor itself.
#[test]
fn the_written_cost_and_the_floor_derive() {
    let salt = [7u8; kdf::SALT_LEN];
    for (memory_kib, iterations, parallelism) in [
        (
            kdf::DEFAULT_ARGON2_MEMORY_KIB,
            kdf::DEFAULT_ARGON2_ITERATIONS,
            kdf::DEFAULT_ARGON2_PARALLELISM,
        ),
        (19_456, 2, 1),
    ] {
        kdf::derive_password_key(b"a password", &salt, memory_kib, iterations, parallelism)
            .unwrap_or_else(|e| panic!("m={memory_kib} t={iterations} p={parallelism}: {e}"));
    }
}
