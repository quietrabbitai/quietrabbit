// Handoff 28 task 213: a test that catches a mutation no existing test noticed
// (main 568ad49d). Included into auth::key_rotation's tests (include!), for its
// Fixture. Every value is invented.

mod mutation_guard_213 {
    use super::*;

    /// R03 (auth/key_rotation.rs read_back): after the new wrapper is promoted,
    /// the read-back refuses a live recovery key that the new data key does not
    /// vouch for, even with the right credential.
    #[tokio::test]
    async fn r03_read_back_refuses_a_recovery_key_the_new_key_does_not_vouch_for() {
        let fx = Fixture::new().await;
        fx.rotate_with_fault(FaultPoint::AfterPromote, Fixture::change_password())
            .await
            .unwrap_err();
        let (pending, new_dek, pk) = pending_with_new_key(&fx).await;

        // Someone with shared.db swaps the live recovery key's MAC.
        let changed =
            sqlx::query("UPDATE user_key_wrappers SET recovery_key_mac_hex = ? WHERE user_id = ?")
                .bind("00".repeat(32))
                .bind(USER)
                .execute(&fx.pool)
                .await
                .unwrap()
                .rows_affected();
        assert_eq!(changed, 1);

        let env = fx.env();
        let err = resume_rotation(&env, &pending, new_dek, Credential::Password(&pk))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, RotationError::ReadBackFailed(m) if m.contains("not vouched")),
            "{err:?}"
        );
    }
}
