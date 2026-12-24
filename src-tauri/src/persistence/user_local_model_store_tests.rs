use chrono::TimeZone;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::ConnectOptions;

use super::*;

const PIN_A: &str = "a80c4f17acd55265feec403c7aef86be0c25983ab279d83f3bcd3abbcb5b8b72";
const PIN_B: &str = "46e0c10c039e019119339687c3c1757cc81b9da49709a3b3924863ba87ca666e";

async fn conn() -> SqliteConnection {
    let mut conn = SqliteConnectOptions::new()
        .filename(":memory:")
        .connect()
        .await
        .expect("in-memory connection");
    crate::persistence::migrations::run_migrations(&mut conn, "keys", None)
        .await
        .expect("keys migrations must apply");
    conn
}

fn name(input: &str) -> LibraryModelName {
    LibraryModelName::parse(input).unwrap()
}

fn new_model(input: &str, pin: &str) -> NewUserModel {
    NewUserModel {
        name: name(input),
        pin: pin.to_owned(),
        size_bytes: 4_000_000_000,
        licence_sha256: Some(PIN_B.to_owned()),
        context_length: Some(8192),
        think_enabled: true,
    }
}

fn at(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, day, 10, 0, 0).unwrap()
}

#[tokio::test]
async fn a_model_is_listed_as_it_was_added() {
    let mut conn = conn().await;
    assert!(list_conn(&mut conn).await.unwrap().is_empty());
    for input in ["mistral:7b", "library/gemma3"] {
        let put = put_after_verified_pull_conn(&mut conn, &new_model(input, PIN_A), at(1)).await;
        assert_eq!(put.unwrap(), Put::Added);
    }
    let listed = list_conn(&mut conn).await.unwrap();
    let names: Vec<&str> = listed.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["gemma3:latest", "mistral:7b"]);
    let expected = UserLocalModel {
        name: name("mistral:7b"),
        pin: PIN_A.to_owned(),
        size_bytes: 4_000_000_000,
        licence_sha256: Some(PIN_B.to_owned()),
        context_length: Some(8192),
        think_enabled: true,
        added_at: "2026-12-01T10:00:00.000Z".to_owned(),
    };
    assert_eq!(listed[1], expected);
    let got = get_conn(&mut conn, &name("mistral:7b")).await.unwrap();
    assert_eq!(got, Some(expected));
    assert_eq!(get_conn(&mut conn, &name("phi4")).await.unwrap(), None);
}

#[tokio::test]
async fn the_first_pin_of_a_name_stays() {
    let mut conn = conn().await;
    let first = new_model("mistral:7b", &format!("sha256:{PIN_A}"));
    put_after_verified_pull_conn(&mut conn, &first, at(1))
        .await
        .unwrap();
    let stored = get_conn(&mut conn, &first.name).await.unwrap().unwrap();
    assert_eq!(stored.pin, PIN_A, "the prefix is not stored");

    let mut same = new_model("mistral:7b", PIN_A);
    same.size_bytes = 1;
    let put = put_after_verified_pull_conn(&mut conn, &same, at(2)).await;
    assert_eq!(put.unwrap(), Put::AlreadyPinned);

    let other = new_model("mistral:7b", PIN_B);
    let put = put_after_verified_pull_conn(&mut conn, &other, at(3)).await;
    assert!(
        matches!(put, Err(UserLocalModelError::PinChanged)),
        "{put:?}"
    );

    assert_eq!(list_conn(&mut conn).await.unwrap(), [stored]);
}

#[tokio::test]
async fn removing_a_model_forgets_its_pin_and_speed_only() {
    let mut conn = conn().await;
    let (added, other, curated) = (name("mistral:7b"), name("phi4"), name("llama3.2:3b"));
    for model in [&added, &other] {
        let new = new_model(model.as_str(), PIN_A);
        put_after_verified_pull_conn(&mut conn, &new, at(1))
            .await
            .unwrap();
    }
    for model in [&added, &other, &curated] {
        speed_put_conn(&mut conn, model, "[1]", at(1))
            .await
            .unwrap();
    }

    assert!(remove_conn(&mut conn, &added).await.unwrap());
    assert_eq!(get_conn(&mut conn, &added).await.unwrap(), None);
    assert_eq!(speed_get_conn(&mut conn, &added).await.unwrap(), None);
    assert!(speed_get_conn(&mut conn, &other).await.unwrap().is_some());
    assert!(!remove_conn(&mut conn, &curated).await.unwrap());
    assert!(speed_get_conn(&mut conn, &curated).await.unwrap().is_some());

    // A removed model can be pinned again, to what it is now.
    let again = new_model("mistral:7b", PIN_B);
    let put = put_after_verified_pull_conn(&mut conn, &again, at(2)).await;
    assert_eq!(put.unwrap(), Put::Added);
}

/// The golden does not show a collation, so the case rule is pinned here.
#[tokio::test]
async fn two_spellings_of_a_name_are_one_model() {
    let mut conn = conn().await;
    let (first, second) = (name("m:8b-Q4_K_M"), name("m:8b-q4_k_m"));
    let put =
        put_after_verified_pull_conn(&mut conn, &new_model(first.as_str(), PIN_A), at(1)).await;
    assert_eq!(put.unwrap(), Put::Added);
    let put =
        put_after_verified_pull_conn(&mut conn, &new_model(second.as_str(), PIN_A), at(2)).await;
    assert_eq!(put.unwrap(), Put::AlreadyPinned);
    let put =
        put_after_verified_pull_conn(&mut conn, &new_model(second.as_str(), PIN_B), at(3)).await;
    assert!(
        matches!(put, Err(UserLocalModelError::PinChanged)),
        "{put:?}"
    );

    let listed = list_conn(&mut conn).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].pin, PIN_A);
    let got = get_conn(&mut conn, &second).await.unwrap().unwrap();
    assert_eq!(got.name.as_str(), "m:8b-Q4_K_M", "the first spelling stays");

    speed_put_conn(&mut conn, &first, "[1]", at(1))
        .await
        .unwrap();
    speed_put_conn(&mut conn, &second, "[2]", at(2))
        .await
        .unwrap();
    let speeds: Vec<(String, String)> =
        sqlx::query_as("SELECT model, samples_json FROM model_speed")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(speeds, [("m:8b-Q4_K_M".to_owned(), "[2]".to_owned())]);
    for spelling in [&first, &second] {
        let speed = speed_get_conn(&mut conn, spelling).await.unwrap();
        assert_eq!(speed.unwrap().samples_json, "[2]");
    }

    assert!(remove_conn(&mut conn, &second).await.unwrap());
    assert_eq!(get_conn(&mut conn, &first).await.unwrap(), None);
    assert_eq!(speed_get_conn(&mut conn, &first).await.unwrap(), None);
}

#[tokio::test]
async fn a_speed_is_replaced_by_the_next_one() {
    let mut conn = conn().await;
    let model = name("llama3.2:3b");
    assert_eq!(speed_get_conn(&mut conn, &model).await.unwrap(), None);
    speed_put_conn(&mut conn, &model, "[1]", at(1))
        .await
        .unwrap();
    speed_put_conn(&mut conn, &model, "[1,2]", at(2))
        .await
        .unwrap();
    assert_eq!(
        speed_get_conn(&mut conn, &model).await.unwrap(),
        Some(ModelSpeed {
            samples_json: "[1,2]".to_owned(),
            updated_at: "2026-12-02T10:00:00.000Z".to_owned(),
        })
    );
    let too_long = "1".repeat(4097);
    assert!(speed_put_conn(&mut conn, &model, &too_long, at(3))
        .await
        .is_err());
    speed_put_conn(&mut conn, &model, &too_long[1..], at(3))
        .await
        .unwrap();
}

/// The table refuses a bad value from any writer. Each row differs from the
/// good one in a single column.
#[tokio::test]
async fn the_tables_refuse_bad_values() {
    let mut conn = conn().await;
    let upper = PIN_A.to_uppercase();
    let short = &PIN_A[1..];
    let long = format!("{PIN_A}a");
    let prefixed = format!("sha256:{PIN_A}");
    let not_hex = format!("g{short}");
    let long_name = "a".repeat(161);
    let good = [
        "'m:latest'".to_owned(),
        format!("'{PIN_A}'"),
        "1".to_owned(),
        "NULL".to_owned(),
        "NULL".to_owned(),
        "0".to_owned(),
        "'t'".to_owned(),
    ];
    let quoted = |v: &str| format!("'{v}'");
    let bad: Vec<(usize, String)> = vec![
        (0, "NULL".to_owned()),
        (0, "''".to_owned()),
        (0, quoted(&long_name)),
        (1, "NULL".to_owned()),
        (1, "''".to_owned()),
        (1, quoted(&upper)),
        (1, quoted(short)),
        (1, quoted(&long)),
        (1, quoted(&prefixed)),
        (1, quoted(&not_hex)),
        (2, "NULL".to_owned()),
        (2, "0".to_owned()),
        (2, "-1".to_owned()),
        (3, quoted(short)),
        (3, quoted(&upper)),
        (3, quoted(&not_hex)),
        (4, "0".to_owned()),
        (4, "-1".to_owned()),
        (5, "NULL".to_owned()),
        (5, "2".to_owned()),
        (6, "NULL".to_owned()),
    ];
    let insert = |values: &[String]| {
        format!(
            "INSERT INTO user_local_models ({COLUMNS}) VALUES ({})",
            values.join(", ")
        )
    };
    for (column, value) in bad {
        let mut values = good.clone();
        values[column] = value;
        let result = sqlx::query(&insert(&values)).execute(&mut conn).await;
        assert!(result.is_err(), "{values:?} must be refused");
    }
    sqlx::query(&insert(&good))
        .execute(&mut conn)
        .await
        .unwrap();

    let long_json = quoted(&"1".repeat(4097));
    for values in [
        "NULL, '[]', 't'".to_owned(),
        "'', '[]', 't'".to_owned(),
        format!("'{long_name}', '[]', 't'"),
        "'m:latest', NULL, 't'".to_owned(),
        format!("'m:latest', {long_json}, 't'"),
        "'m:latest', '[]', NULL".to_owned(),
    ] {
        let sql =
            format!("INSERT INTO model_speed (model, samples_json, updated_at) VALUES ({values})");
        let result = sqlx::query(&sql).execute(&mut conn).await;
        assert!(result.is_err(), "{values} must be refused");
    }
}

#[tokio::test]
async fn a_stored_name_the_parser_would_not_write_is_not_returned() {
    let mut conn = conn().await;
    for stored in ["evil.example/m:latest", "untagged", "library/m:latest"] {
        sqlx::query(&format!(
            "INSERT INTO user_local_models ({COLUMNS})
             VALUES ('{stored}', '{PIN_A}', 1, NULL, NULL, 0, 't')"
        ))
        .execute(&mut conn)
        .await
        .unwrap();
    }
    assert!(list_conn(&mut conn).await.unwrap().is_empty());
    assert_eq!(get_conn(&mut conn, &name("untagged")).await.unwrap(), None);
}

/// The real opener: an empty account gets the tables, and what is written is
/// there on the next open.
#[tokio::test]
async fn the_models_are_kept_in_the_accounts_keys_database() {
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved_root = std::env::var("QR_DATA_ROOT").ok();
    let tempdir = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", tempdir.path());
    let key = "1".repeat(64);
    let open =
        || crate::persistence::integration_keys_store::open_integration_keys_db("test-user", &key);

    let outcome = async {
        let mut first = open().await?;
        let new = new_model("mistral:7b", PIN_A);
        put_after_verified_pull_conn(&mut first, &new, at(1))
            .await
            .unwrap();
        sqlx::Connection::close(first).await?;
        let mut second = open().await?;
        let listed = list_conn(&mut second).await.unwrap();
        sqlx::Connection::close(second).await?;
        Ok::<_, crate::persistence::integration_keys_store::IntegrationKeysStoreError>(listed)
    }
    .await;

    match saved_root {
        Some(v) => std::env::set_var("QR_DATA_ROOT", v),
        None => std::env::remove_var("QR_DATA_ROOT"),
    }
    assert_eq!(outcome.unwrap().len(), 1);
}
