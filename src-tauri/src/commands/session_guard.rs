// src-tauri/src/commands/session_guard.rs
//
// Which IPC commands may run with no account signed in (items.id=638,
// plan IMPL-P1-S7 step 3).
//
// Every registered command checks for a session before it does anything,
// unless it is listed here with a reason. A command counts as checked when its
// own body (the #[tauri::command] function, not a helper it calls) either
//   - calls auth::session::require_session, or
//   - takes a writer lease and propagates its error with `?`
//     (writer_gate::command / lease_for_session refuse with "not logged in"
//     when no key is resident, the same answer require_session gives).
// The source scan at the bottom fails when a registered command does neither
// and is not listed, and when a listed command no longer exists.
//
// THE LIST. Chat-PM signed off five entries on 2026-10-09 (items.id=638):
// login, get_session, get_health, get_capability_profile and
// get_hardware_profile. Every later entry needs a stated reason and Chat-PM
// sign-off; the ones below marked `signed_off: false` are proposals from
// handoff 7 awaiting that sign-off. Each is pre-login by nature: refusing it
// with no session would break the flow it exists for.

/// One command allowed to run with no session.
pub struct SessionExempt {
    /// `module::function`, as registered in ipc.rs.
    pub command: &'static str,
    pub reason: &'static str,
    /// True for the entries Chat-PM signed off (items.id=638, 2026-10-09).
    pub signed_off: bool,
}

pub const SESSION_EXEMPT: &[SessionExempt] = &[
    SessionExempt {
        command: "auth::login",
        reason: "creates the session",
        signed_off: true,
    },
    SessionExempt {
        command: "auth::get_session",
        reason: "answers whether a session exists",
        signed_off: true,
    },
    SessionExempt {
        command: "system::get_health",
        reason: "the start screen shows local AI status before sign-in; reads account data only \
                 under a writer lease when a session exists",
        signed_off: true,
    },
    SessionExempt {
        command: "system::get_capability_profile",
        reason: "installed local models and benchmark status, no account data",
        signed_off: true,
    },
    SessionExempt {
        command: "system::get_hardware_profile",
        reason: "cached hardware probe in shared.db, no account data",
        signed_off: true,
    },
    SessionExempt {
        command: "auth::logout",
        reason: "sign-out must work from the lock screen after an idle lock has already \
                 cleared the key (items.id=778 ruling: ending a session is never refused)",
        signed_off: false,
    },
    SessionExempt {
        command: "key_rotation::restore_with_recovery_phrase",
        reason: "the forgotten-password path: runs before sign-in and verifies the recovery \
                 phrase itself",
        signed_off: false,
    },
    SessionExempt {
        command: "key_rotation::cancel_interrupted_rotation_with_password",
        reason: "unlock-time recovery of an interrupted key change: runs before sign-in and \
                 verifies the password itself",
        signed_off: false,
    },
    SessionExempt {
        command: "key_rotation::cancel_interrupted_rotation_with_phrase",
        reason: "unlock-time recovery of an interrupted key change: runs before sign-in and \
                 verifies the recovery phrase itself",
        signed_off: false,
    },
    SessionExempt {
        command: "key_rotation::get_rotation_status",
        reason: "polled by the progress screen during the restore rotation, which runs before \
                 sign-in; reads no secret and no account database without a session",
        signed_off: false,
    },
    SessionExempt {
        command: "key_rotation::cancel_writer_wait",
        reason: "cancels a wait only; the restore rotation's writer wait runs before sign-in, \
                 where it passes no user and cancels any wait",
        signed_off: false,
    },
    SessionExempt {
        command: "cloud_chat_pane::close_cloud_chat_pane",
        reason: "closing only: takes a pane off screen and frees it; refusing it after a \
                 lock would leave a signed-in provider page showing",
        signed_off: false,
    },
    SessionExempt {
        command: "cloud_chat_pane::close_cloud_chat_popup",
        reason: "closing only: closes a provider's sign-in popup; refusing it after a lock \
                 would leave the popup showing",
        signed_off: false,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    fn src_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
    }

    /// Everything before the file's inline test module.
    fn production_text(text: &str) -> &str {
        let re =
            regex::Regex::new(r"(?m)^#\[cfg\(test\)\]\s*\n\s*(?:pub\(crate\)\s+)?mod\s+\w+\s*\{")
                .unwrap();
        re.find(text).map_or(text, |m| &text[..m.start()])
    }

    /// The command function from `pub async fn name(` to the closing brace at
    /// column 0.
    fn fn_text<'a>(text: &'a str, name: &str) -> Option<&'a str> {
        let re = regex::Regex::new(&format!(
            r"(?m)^\s*pub(?:\([a-z]+\))?\s+(?:async\s+)?fn\s+{name}\s*[(<]"
        ))
        .unwrap();
        let start = re.find(text)?.start();
        let end = text[start..]
            .find("\n}\n")
            .map_or(text.len(), |i| start + i);
        Some(&text[start..end])
    }

    fn registered() -> Vec<(String, String)> {
        let ipc = std::fs::read_to_string(src_dir().join("ipc.rs")).unwrap();
        let start = ipc.find("collect_commands![").unwrap();
        let end = start + ipc[start..].find("])").unwrap();
        let re = regex::Regex::new(r"commands::(\w+)::(\w+),").unwrap();
        re.captures_iter(&ipc[start..end])
            .map(|c| (c[1].to_owned(), c[2].to_owned()))
            .collect()
    }

    /// Whether a command body checks for a session itself.
    fn checks_session(body: &str) -> bool {
        // A writer lease whose error is propagated: `writer_gate::command(&key_registry).await?`
        // or `writer_gate::lease_for_session(&key_registry, Kind::X).await?`, possibly
        // with a map_err before the `?`. A lease matched in a `match` (get_health)
        // does not count: that command carries on without a session.
        let lease = regex::Regex::new(
            r"writer_gate::(?:command|lease_for_session)\([^;{]*?\)\s*\.await\s*(?:\.map_err\([^;]*?\))?\?",
        )
        .unwrap();
        body.contains("require_session(") || lease.is_match(body)
    }

    #[test]
    fn every_registered_command_checks_for_a_session_or_is_listed() {
        let commands = registered();
        assert!(
            commands.len() > 150,
            "ipc.rs parse found only {}",
            commands.len()
        );
        let mut unchecked = Vec::new();
        let mut listed_and_checked = Vec::new();
        for (module, name) in &commands {
            let path = src_dir().join("commands").join(format!("{module}.rs"));
            let text = std::fs::read_to_string(&path).unwrap();
            let body = fn_text(production_text(&text), name)
                .unwrap_or_else(|| panic!("registered command {module}::{name} not found"));
            let key = format!("{module}::{name}");
            let listed = SESSION_EXEMPT.iter().any(|e| e.command == key);
            match (checks_session(body), listed) {
                (false, false) => unchecked.push(key),
                (true, true) => listed_and_checked.push(key),
                _ => {}
            }
        }
        assert!(
            unchecked.is_empty(),
            "these commands run with no session and are not in SESSION_EXEMPT: {unchecked:?}"
        );
        // An exempt entry for a command that now checks is stale.
        assert!(
            listed_and_checked.is_empty(),
            "listed in SESSION_EXEMPT but already checking for a session: {listed_and_checked:?}"
        );
        for e in SESSION_EXEMPT {
            let (m, n) = e.command.split_once("::").unwrap();
            assert!(
                commands.iter().any(|(cm, cn)| cm == m && cn == n),
                "SESSION_EXEMPT lists {}, which is not a registered command",
                e.command
            );
            assert!(!e.reason.trim().is_empty(), "{} has no reason", e.command);
        }
    }

    #[test]
    fn the_signed_off_exempt_list_is_the_five_chat_pm_approved() {
        let signed: Vec<&str> = SESSION_EXEMPT
            .iter()
            .filter(|e| e.signed_off)
            .map(|e| e.command)
            .collect();
        assert_eq!(
            signed,
            [
                "auth::login",
                "auth::get_session",
                "system::get_health",
                "system::get_capability_profile",
                "system::get_hardware_profile",
            ]
        );
    }

    #[test]
    fn the_scan_tells_a_propagated_lease_from_a_matched_one() {
        assert!(checks_session(
            "let _lease = crate::auth::writer_gate::command(&key_registry).await?;"
        ));
        assert!(checks_session(
            "let _l = writer_gate::lease_for_session(&key_registry, Kind::Ingest)\n        .await\n        .map_err(|e| e.to_string())?;"
        ));
        assert!(checks_session(
            "let s = crate::auth::session::require_session(&key_registry).await?;"
        ));
        assert!(!checks_session(
            "match crate::auth::writer_gate::command(&key_registry).await { Ok(_l) => 1, Err(_) => 0 }"
        ));
        // A later `?` inside a match arm is not the lease's (get_health).
        assert!(!checks_session(
            "match writer_gate::command(&key_registry).await {\n    Ok(_lease) => read(&pool).await?,\n    Err(GateError::NotLoggedIn) => false,\n};"
        ));
        assert!(!checks_session("let user = key_registry.user_id().await;"));
    }

    /// The guard itself, on commands that had none on 9a9f2b9: with nobody
    /// signed in each answers "not logged in" and does nothing.
    #[tokio::test]
    async fn commands_that_had_no_guard_refuse_with_no_session() {
        use tauri::Manager;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        let app = crate::test_support::mock_app_with_registry(pool);
        let registry = app.state::<crate::auth::registry::KeyRegistry>();
        let pool = app.state::<sqlx::SqlitePool>();
        let not_logged_in = crate::auth::session::NOT_LOGGED_IN.to_owned();

        assert_eq!(
            crate::commands::model_install::list_local_models(registry.clone(), pool.clone())
                .await
                .err(),
            Some(not_logged_in.clone())
        );
        assert_eq!(
            crate::commands::model_install::enable_local_model(
                registry.clone(),
                pool.clone(),
                "any".to_owned()
            )
            .await
            .err(),
            Some(not_logged_in.clone())
        );
        assert_eq!(
            crate::commands::notifications::dismiss_notification(
                registry.clone(),
                "n-1".to_owned()
            )
            .await
            .err(),
            Some(not_logged_in.clone())
        );
        assert_eq!(
            crate::commands::cloud_chat_pane::list_active_providers(registry.clone(), pool.clone())
                .await
                .err(),
            Some(not_logged_in.clone())
        );
        assert_eq!(
            crate::commands::onboarding::submit_onboarding_persona_selection(
                registry.clone(),
                vec![]
            )
            .await
            .err(),
            Some(not_logged_in)
        );
    }
    /// items.id=638: no registered command takes the account from the
    /// webview: no `user_id` argument, and every deserialized request
    /// struct's `user_id` field is `#[serde(skip)]` (the command fills it
    /// from the session).
    #[test]
    fn no_command_reads_a_user_id_from_the_webview() {
        let mut with_arg = Vec::new();
        let mut signatures = String::new();
        let user_id_arg = regex::Regex::new(r"\buser_id\s*:").unwrap();
        for (m, n) in registered() {
            let path = src_dir().join("commands").join(format!("{m}.rs"));
            let text = std::fs::read_to_string(&path).unwrap();
            let body = fn_text(production_text(&text), &n).unwrap_or("");
            let sig = &body[..body.find(") ->").unwrap_or(body.len())];
            signatures.push_str(sig);
            if user_id_arg.is_match(sig) {
                with_arg.push(format!("{m}::{n}"));
            }
        }
        assert!(
            with_arg.is_empty(),
            "commands still take user_id: {with_arg:?}"
        );

        let mut unskipped = Vec::new();
        let dir = src_dir().join("commands");
        let derive = regex::Regex::new(r"(?s)#\[derive\([^)]*\bDeserialize\b[^)]*\)\]\s*(?:#\[[^\]]*\]\s*)*pub struct (\w+)\s*\{(.*?)\n\}").unwrap();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            for c in derive.captures_iter(&text) {
                // Only a struct a registered command takes as an argument.
                if !signatures.contains(&format!(": {}", &c[1])) {
                    continue;
                }
                let fields = &c[2];
                if let Some(at) = fields.find("pub user_id:") {
                    let before = fields[..at].trim_end();
                    let last = before.lines().last().unwrap_or("").trim();
                    if last != "#[serde(skip)]" {
                        unskipped.push(format!("{}: {}", path.display(), &c[1]));
                    }
                }
            }
        }
        assert!(
            unskipped.is_empty(),
            "request structs with a webview user_id: {unskipped:?}"
        );
    }
    /// items.id=638: every registered command that takes a Persona id, as an
    /// argument or in its request, checks it against the session's account.
    #[test]
    fn every_command_that_takes_a_persona_id_checks_it() {
        let field = regex::Regex::new(r"(?s)pub struct (\w+)\s*\{([^}]*)\}").unwrap();
        let mut with_persona = std::collections::BTreeSet::new();
        for entry in std::fs::read_dir(src_dir().join("commands")).unwrap() {
            let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            for c in field.captures_iter(&text) {
                if c[2].contains("pub persona_id:") {
                    with_persona.insert(c[1].to_owned());
                }
            }
        }
        let arg = regex::Regex::new(r"\bpersona_id\s*:").unwrap();
        let mut unchecked = Vec::new();
        for (m, n) in registered() {
            let path = src_dir().join("commands").join(format!("{m}.rs"));
            let text = std::fs::read_to_string(&path).unwrap();
            let body = fn_text(production_text(&text), &n).unwrap_or("");
            let sig = &body[..body.find(") ->").unwrap_or(body.len())];
            let takes =
                arg.is_match(sig) || with_persona.iter().any(|s| sig.contains(&format!(": {s}")));
            if takes && !body.contains("require_persona") {
                unchecked.push(format!("{m}::{n}"));
            }
        }
        assert!(
            unchecked.is_empty(),
            "commands that take a persona_id unchecked: {unchecked:?}"
        );
    }

    /// The check itself on commands that had none on 9a9f2b9: another
    /// account's Persona, and an id that is not a canonical UUID, both answer
    /// "persona_not_found", before anything is read.
    #[tokio::test]
    async fn another_accounts_persona_is_refused_like_a_missing_one() {
        use tauri::Manager;
        const THEIRS: &str = "7a1b2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
        let pool = crate::test_support::memory_pool_with_persona("someone-else", THEIRS).await;
        let app = crate::test_support::mock_app_with_registry(pool);
        crate::test_support::populate_registry(
            &app.state::<crate::auth::registry::KeyRegistry>(),
            "user-a",
            [0x5Au8; crate::auth::kdf::MASTER_KEY_LEN],
        )
        .await;
        for persona in [THEIRS, "../user-a", "persona-1"] {
            let chats =
                crate::commands::chats::list_chats(persona.to_owned(), app.state(), app.state())
                    .await;
            assert_eq!(
                chats.err().as_deref(),
                Some(crate::auth::session::PERSONA_NOT_FOUND)
            );
            let folder = crate::commands::group::get_group_sync_folder(
                persona.to_owned(),
                "group-1".to_owned(),
                app.state(),
                app.state(),
            )
            .await;
            assert_eq!(
                folder.err().as_deref(),
                Some(crate::auth::session::PERSONA_NOT_FOUND)
            );
        }
    }
}
