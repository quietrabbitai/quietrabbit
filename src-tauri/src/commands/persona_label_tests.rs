// The second copy of a Persona's name (items.id=1083), on real encrypted files.

use super::damaged_file_tests::{break_first_page, Account, PASSWORD};
use crate::auth::registry::{key_hex, KeyRegistry};
use crate::commands::key_rotation::DamagedKind as K;
use crate::persistence::{persona_label_store, persona_registry_store as registry};
use tauri::Manager;

const NAME: &str = "Cardiology visits";

async fn persona_of(account: &Account) -> String {
    sqlx::query_scalar("SELECT persona_id FROM user_personas")
        .fetch_one(&account.env.pool)
        .await
        .unwrap()
}

async fn entry(account: &Account, persona: &str) -> Option<registry::PersonaRegistryEntry> {
    let mut conn = registry::open(&account.user_id, &key_hex(&account.dek))
        .await
        .unwrap();
    registry::get_conn(&mut conn, persona).await.unwrap()
}

/// Signed up, then the Persona given a name, type and colour, then signed in
/// once more and out again.
async fn named() -> (Account, String) {
    let account = Account::new().await;
    let persona = persona_of(&account).await;
    account
        .keys_sql(&[&format!(
            "UPDATE persona_registry SET display_name = '{NAME}', persona_type = 'standard', \
             color = '#123456' WHERE persona_id = '{persona}'"
        )])
        .await;
    account.sign_in(PASSWORD).await.unwrap();
    account.app.state::<KeyRegistry>().clear().await;
    account.closed().await;
    (account, persona)
}

fn personal(account: &Account, persona: &str) -> std::path::PathBuf {
    account
        .dir()
        .join("personas")
        .join(persona)
        .join("personal.db")
}

async fn told(account: &Account) -> Vec<K> {
    crate::commands::key_rotation::get_damaged_data_notice(account.app.state(), account.app.state())
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.kind)
        .collect()
}

#[tokio::test]
async fn names_come_back_after_a_lost_settings_file() {
    let (account, persona) = named().await;
    let before = entry(&account, &persona).await.unwrap();
    account.closed().await;
    break_first_page(&account.keys());

    account.sign_in(PASSWORD).await.unwrap();
    assert_eq!(entry(&account, &persona).await, Some(before));
    let told = told(&account).await;
    assert!(told.contains(&K::SettingsUnreadable), "{told:?}");
    assert!(
        !told.contains(&K::NamesLost),
        "nothing stayed lost: {told:?}"
    );
    let shared = std::fs::read(crate::providers::utils::db_path_shared()).unwrap();
    assert!(!shared.windows(NAME.len()).any(|w| w == NAME.as_bytes()));
}

#[tokio::test]
async fn a_name_with_no_copy_left_is_said_to_be_lost() {
    let (account, persona) = named().await;
    account.add_persona_facts_file("p-proof").await;
    std::fs::remove_file(personal(&account, &persona)).unwrap();
    crate::persistence::migrations::forget_migrated_files_of_user(&account.user_id);
    break_first_page(&account.keys());

    account.sign_in(PASSWORD).await.unwrap();
    assert_eq!(entry(&account, &persona).await, None);
    let told = told(&account).await;
    assert!(told.contains(&K::NamesLost), "{told:?}");
}

#[tokio::test]
async fn a_facts_file_made_again_gets_its_copy_back() {
    let (account, persona) = named().await;
    break_first_page(&personal(&account, &persona));
    account.sign_in(PASSWORD).await.unwrap();
    crate::commands::persona_files::set_aside_damaged_persona_file(
        persona.clone(),
        K::PersonalFacts,
        account.app.state(),
        account.app.state(),
    )
    .await
    .unwrap();
    let copy = persona_label_store::read(&account.user_id, &key_hex(&account.dek), &persona)
        .await
        .unwrap();
    assert_eq!(copy.unwrap().display_name, NAME);
}

#[tokio::test]
async fn a_new_persona_has_its_copy_at_once() {
    let account = Account::new().await;
    account.sign_in(PASSWORD).await.unwrap();
    let hex = key_hex(&account.dek);
    let made = crate::persistence::persona_store::create_persona(
        &account.env.pool,
        "6f1c2b9e-4d3a-4c1e-9b7f-0a5e8d2c1b41",
        NAME,
        "protected",
        &account.user_id,
        &hex,
        None,
    )
    .await
    .unwrap();
    let copy = persona_label_store::read(&account.user_id, &hex, &made.id)
        .await
        .unwrap();
    assert_eq!(copy, entry(&account, &made.id).await);
}

fn sources(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
    for item in std::fs::read_dir(dir).unwrap() {
        let path = item.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            out.push((name, std::fs::read_to_string(&path).unwrap()));
        }
    }
}

/// What reads personal.db to send it somewhere (the Persona share, both sync
/// engines, group sync) names each table it takes, and only the store names this
/// one. And nothing changes a registry entry in place, so a copy is never stale
/// about the type.
#[test]
fn only_the_store_names_the_copy() {
    let mut files = Vec::new();
    sources(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    for (name, text) in files {
        if name != "persona_label_store.rs" && name != "persona_label_tests.rs" {
            let code = text.split("#[cfg(test)]").next().unwrap();
            assert!(
                !code.contains("persona_label (") && !code.contains("FROM persona_label"),
                "{name}"
            );
        }
        if !name.ends_with("_tests.rs") && !name.starts_with("persona_registry") {
            let code = text.split("#[cfg(test)]").next().unwrap();
            assert!(
                !code.contains("persona_registry_store::upsert_conn"),
                "{name}"
            );
        }
    }
}

#[tokio::test]
async fn the_registry_wins_over_an_older_copy() {
    let (account, persona) = named().await;
    account
        .keys_sql(&[&format!(
            "UPDATE persona_registry SET display_name = 'Newer', persona_type = 'protected' \
             WHERE persona_id = '{persona}'"
        )])
        .await;
    account.sign_in(PASSWORD).await.unwrap();
    let now = entry(&account, &persona).await.unwrap();
    assert_eq!(now.display_name, "Newer");
    let copy = persona_label_store::read(&account.user_id, &key_hex(&account.dek), &persona)
        .await
        .unwrap();
    assert_eq!(copy, Some(now));
}

/// The sign-in step, with nothing to change, does not write to the facts file.
/// (Other steps of a sign-in open it too, for their own reasons.)
#[tokio::test]
async fn a_step_with_nothing_to_change_leaves_the_facts_file_as_it_was() {
    let (account, persona) = named().await;
    let path = personal(&account, &persona);
    // Work the earlier sign-in left running may still be writing: wait for the
    // file to hold still.
    let wal = super::damaged_file_tests::sidecar(&path, "-wal");
    let state = || {
        let pending = std::fs::metadata(&wal).map_or(0, |m| m.len());
        (std::fs::read(&path).unwrap(), pending)
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut last = state();
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let now = state();
        if now == last && now.1 == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the file keeps changing"
        );
        last = now;
    }
    let before = std::fs::read(&path).unwrap();
    let written = std::fs::metadata(&path).unwrap().modified().unwrap();
    let hex = key_hex(&account.dek);
    persona_label_store::reconcile(&account.env.pool, &account.user_id, &hex).await;
    assert!(
        std::fs::read(&path).unwrap() == before,
        "the facts file was written"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        written
    );
    assert_eq!(std::fs::metadata(&wal).map_or(0, |m| m.len()), 0);
}

/// What the step costs. Run by hand:
/// `cargo test --lib -- --ignored --nocapture names_step_cost`.
#[tokio::test]
#[ignore = "a measurement, not a check"]
async fn names_step_cost() {
    let account = Account::new().await;
    account.sign_in(PASSWORD).await.unwrap();
    let hex = key_hex(&account.dek);
    for count in [1usize, 10] {
        let have: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_personas")
            .fetch_one(&account.env.pool)
            .await
            .unwrap();
        for n in have as usize..count {
            crate::persistence::persona_store::create_persona(
                &account.env.pool,
                &format!("6f1c2b9e-4d3a-4c1e-9b7f-0a5e8d2c1b{n:02}"),
                "P",
                "standard",
                &account.user_id,
                &hex,
                None,
            )
            .await
            .unwrap();
        }
        for turn in ["first", "second", "third"] {
            crate::persistence::migrations::forget_migrated_files_of_user(&account.user_id);
            let started = std::time::Instant::now();
            persona_label_store::reconcile(&account.env.pool, &account.user_id, &hex).await;
            println!("{count} Persona(s), {turn}: {:?}", started.elapsed());
        }
    }
}
