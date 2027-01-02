//! items.id=939: the user's answer to a card. This is the only place a web search
//! is opened, and only for an offer the user just answered: the row in the
//! disclosure log is written first, and without it nothing is opened.
//!
//! RECORDED EXCEPTION (decisions.id=1007 addendum (b)) to the rule that raw values
//! are never written to the disclosure log: the approved search text is kept
//! (encrypted, disclosure_log.search_query) so What QR shared can show what left.
//! It covers that text only, and not its high-risk details (items.id=1087,
//! decisions.id=1012 addendum (10)): the record keeps each one's kind in brackets.
//! The search itself opens unchanged. Rows written before this are not rewritten.

use std::future::Future;
use std::pin::Pin;

use super::address::{clean_query, search_address, QueryError};
use super::approval::{Answer, Card, Choice, Notice, Owner, Pending, WebSearchStore};
use super::check::Classifier;
use super::detect::{card_for, held_back, Sources};
use crate::conductor::privacy::{gate3, high_risk};
use crate::provider_credentials::opener::UrlOpener;

/// The disclosure log events of a web search.
pub const EVENT_OPENED: &str = "websearch_opened";
pub const EVENT_OPENED_PRIVATE: &str = "websearch_opened_private";
pub const EVENT_CANCELLED: &str = "websearch_cancelled";

/// The disclosure log's provider id for a web search, and its name.
pub const PROVIDER_ID: &str = "duckduckgo";
pub const PROVIDER_NAME: &str = "DuckDuckGo";

/// Where the answer is recorded.
pub trait SearchLog: Send + Sync {
    /// `query` is None for a cancelled search.
    fn record<'a>(
        &'a self,
        run_id: &'a str,
        event_type: &'static str,
        query: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<(), ()>> + Send + 'a>>;
}

/// The codes the frontend words. None of them carries the search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WebSearchError {
    #[error("web_search_not_waiting")]
    NotWaiting,
    #[error("web_search_local_only")]
    LocalOnly,
    #[error("web_search_setting_unreadable")]
    SettingUnreadable,
    #[error("web_search_record_failed")]
    RecordFailed,
    #[error("web_search_empty")]
    Empty,
    #[error("web_search_too_long")]
    TooLong,
}

#[derive(Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The browser was asked to open the search.
    Opened {
        query: String,
    },
    /// Approved and recorded, but no browser could be started.
    OpenFailed {
        query: String,
    },
    Cancelled,
}

impl std::fmt::Debug for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Outcome::Opened { .. } => "Outcome::Opened",
            Outcome::OpenFailed { .. } => "Outcome::OpenFailed",
            Outcome::Cancelled => "Outcome::Cancelled",
        })
    }
}

/// Spend the offer `id` as `choice` says.
#[allow(clippy::too_many_arguments)] // the store, the offer and its three seams
pub async fn answer(
    store: &WebSearchStore,
    owner: &Owner,
    id: &str,
    choice: Choice,
    sources: &dyn Sources,
    log: &dyn SearchLog,
    opener: &dyn UrlOpener,
) -> Result<Outcome, WebSearchError> {
    let (run_id, answer) = store
        .answer(owner, id, choice)
        .ok_or(WebSearchError::NotWaiting)?;
    let (query, included_private) = match answer {
        Answer::Cancelled => {
            // Nothing leaves either way, so a failed record changes nothing.
            if log.record(&run_id, EVENT_CANCELLED, None).await.is_err() {
                log::warn!("web search: the cancelled search could not be recorded");
            }
            return Ok(Outcome::Cancelled);
        }
        Answer::Send {
            text,
            included_private,
        } => (text, included_private),
    };
    // The setting may have changed since the card went up.
    if let Some(notice) = held_back(sources.ceiling().await) {
        return Err(match notice {
            Notice::SettingUnreadable => WebSearchError::SettingUnreadable,
            _ => WebSearchError::LocalOnly,
        });
    }
    let address = search_address(&query).map_err(|_| WebSearchError::NotWaiting)?;
    let event = if included_private {
        EVENT_OPENED_PRIVATE
    } else {
        EVENT_OPENED
    };
    log.record(&run_id, event, Some(&query))
        .await
        .map_err(|()| WebSearchError::RecordFailed)?;
    Ok(match opener.open(&address) {
        Ok(()) => Outcome::Opened { query },
        Err(_) => {
            log::warn!("web search: the browser could not be opened");
            Outcome::OpenFailed { query }
        }
    })
}

/// The user's own text for the offer `id`: checked again and put up as a new
/// offer. An edit is never opened directly.
pub async fn edit(
    store: &WebSearchStore,
    owner: &Owner,
    id: &str,
    text: &str,
    sources: &dyn Sources,
    classifier: &dyn Classifier,
) -> Result<Card, WebSearchError> {
    let run_id = store
        .waiting_run(owner, id)
        .ok_or(WebSearchError::NotWaiting)?;
    let query = clean_query(text).map_err(|e| match e {
        QueryError::TooLong => WebSearchError::TooLong,
        QueryError::Empty | QueryError::BadAddress => WebSearchError::Empty,
    })?;
    let card = match held_back(sources.ceiling().await) {
        Some(notice) => Card::Notice(notice),
        None => card_for(&query, true, sources, classifier).await,
    };
    let pending = Pending {
        run_id,
        card: card.clone(),
    };
    if !store.swap(owner, id, pending) {
        return Err(WebSearchError::NotWaiting);
    }
    Ok(card)
}

/// `query` as the record keeps it: every high-risk detail replaced by the review's
/// general words for its kind. None when the check did not run or a detail is still
/// found afterwards, and then nothing may be stored.
fn record_text(query: &str, find: impl Fn(&str) -> Vec<high_risk::Hit>) -> Option<String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut text = query.to_owned();
        // A second round catches what a replacement joined together.
        for _ in 0..3 {
            let mut hits = find(&text);
            if hits.is_empty() {
                return Some(text);
            }
            hits.sort_by_key(|h| (h.start, std::cmp::Reverse(h.end)));
            let mut out = String::new();
            let mut at = 0;
            for hit in hits {
                if hit.start >= at {
                    out.push_str(&text[at..hit.start]);
                    out.push_str(gate3::high_risk_words(hit.kind).1);
                }
                at = at.max(hit.end);
            }
            out.push_str(&text[at..]);
            text = out;
        }
        None
    }))
    .ok()
    .flatten()
}

/// The app's log: one disclosure_log row in the Persona's encrypted personal.db.
pub struct DbSearchLog<'a> {
    pub user_id: &'a str,
    pub persona_id: &'a str,
    pub key_hex: &'a str,
}

impl SearchLog for DbSearchLog<'_> {
    fn record<'a>(
        &'a self,
        run_id: &'a str,
        event_type: &'static str,
        query: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<(), ()>> + Send + 'a>> {
        Box::pin(async move {
            // Here, at the one writer, so no caller can forget it.
            let kept = match query {
                Some(q) => Some(record_text(q, high_risk::locate_all).ok_or_else(|| {
                    log::warn!("web search: the text could not be checked, so no row is written")
                })?),
                None => None,
            };
            crate::persistence::disclosure_log_store::write_web_search(
                self.user_id,
                self.persona_id,
                self.key_hex,
                run_id,
                event_type,
                kept.as_deref(),
            )
            .await
            .map_err(|_| log::warn!("web search: the disclosure row could not be written"))
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::conductor::tokens::ExternalAccess;
    use crate::conductor::web_search::check::tests::Fake;
    use crate::conductor::web_search::check::{CheckError, Checked};
    use crate::conductor::web_search::detect::propose;
    use crate::conductor::web_search::detect::tests::{Fixed, Model};
    use std::sync::{Arc, Mutex};

    type Events = Arc<Mutex<Vec<String>>>;

    struct Log {
        events: Events,
        fails: bool,
    }

    impl SearchLog for Log {
        fn record<'a>(
            &'a self,
            _run_id: &'a str,
            event_type: &'static str,
            query: Option<&'a str>,
        ) -> Pin<Box<dyn Future<Output = Result<(), ()>> + Send + 'a>> {
            Box::pin(async move {
                if self.fails {
                    return Err(());
                }
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("row {event_type} {}", query.unwrap_or("-")));
                Ok(())
            })
        }
    }

    struct Opener {
        events: Events,
        fails: bool,
    }

    impl UrlOpener for Opener {
        fn open(&self, url: &str) -> Result<(), String> {
            self.events.lock().unwrap().push(format!("open {url}"));
            if self.fails {
                Err("no launcher".to_owned())
            } else {
                Ok(())
            }
        }
    }

    struct Rig {
        store: WebSearchStore,
        events: Events,
        log: Log,
        opener: Opener,
        sources: Fixed,
    }

    impl Rig {
        fn new() -> Self {
            let events = Events::default();
            Rig {
                store: WebSearchStore::default(),
                log: Log {
                    events: events.clone(),
                    fails: false,
                },
                opener: Opener {
                    events: events.clone(),
                    fails: false,
                },
                sources: Fixed {
                    ceiling: Some(ExternalAccess::AnonymousRequired),
                    saved: Some(vec!["Zeta-9".to_owned()]),
                },
                events,
            }
        }

        fn put(&self, card: Card) -> String {
            let Card::Offer { id, .. } = &card else {
                panic!("an offer: {card:?}");
            };
            let id = id.clone();
            assert!(self.store.publish(
                self.store.epoch(),
                owner(),
                Pending {
                    run_id: "run-1".to_owned(),
                    card
                }
            ));
            id
        }

        async fn answer(
            &self,
            owner: &Owner,
            id: &str,
            choice: Choice,
        ) -> Result<Outcome, WebSearchError> {
            answer(
                &self.store,
                owner,
                id,
                choice,
                &self.sources,
                &self.log,
                &self.opener,
            )
            .await
        }

        fn opened(&self) -> Vec<String> {
            self.events
                .lock()
                .unwrap()
                .iter()
                .filter_map(|e| e.strip_prefix("open "))
                .map(str::to_owned)
                .collect()
        }
    }

    fn owner() -> Owner {
        Owner {
            user_id: "u".to_owned(),
            persona_id: "p".to_owned(),
            context_key: "chat-1".to_owned(),
        }
    }

    fn sent_q(url: &str) -> String {
        let url = reqwest::Url::parse(url).unwrap();
        assert_eq!(url.host_str(), Some("duckduckgo.com"));
        let pairs: Vec<_> = url.query_pairs().collect();
        assert_eq!(pairs.len(), 1);
        pairs[0].1.to_string()
    }

    const PROTECTED: &str = "clinic near 14 Elm Street for Dana Reyes, plan Zeta-9";

    fn filter() -> Fake {
        Fake(Ok(vec![
            ("14 Elm Street", "private_address"),
            ("Dana Reyes", "private_person"),
        ]))
    }

    async fn protected_card(rig: &Rig, classifier: &Fake) -> Option<Card> {
        let turns = vec!["find a clinic".to_owned()];
        let model = Model::says("SEARCH: clinic near 14 Elm Street for Dana Reyes, plan Zeta-9");
        propose(
            &turns,
            (Some("llama3.1:8b"), None),
            &model,
            &rig.sources,
            classifier,
        )
        .await
    }

    #[tokio::test]
    async fn query_with_protected_content_is_held_at_the_gate() {
        let rig = Rig::new();
        let card = protected_card(&rig, &filter()).await.expect("card");
        assert!(matches!(
            &card,
            Card::Offer { checked: Checked::Sensitive { as_written, cleaned: Some(_) }, .. }
                if as_written == PROTECTED
        ));
        // No answer: nothing opened.
        let id = rig.put(card.clone());
        assert!(rig.opened().is_empty());
        // The plain button, a wrong id and another owner send nothing.
        for (who, id, choice) in [
            (owner(), id.as_str(), Choice::Search),
            (owner(), "wrong", Choice::Cleaned),
            (
                Owner {
                    persona_id: "other".to_owned(),
                    ..owner()
                },
                id.as_str(),
                Choice::Cleaned,
            ),
        ] {
            assert_eq!(
                rig.answer(&who, id, choice).await,
                Err(WebSearchError::NotWaiting)
            );
        }
        // Cancel.
        assert_eq!(
            rig.answer(&owner(), &id, Choice::Cancel).await,
            Ok(Outcome::Cancelled)
        );
        // A restart: a new store holds nothing.
        let restarted = Rig::new();
        assert_eq!(
            restarted.answer(&owner(), &id, Choice::Cleaned).await,
            Err(WebSearchError::NotWaiting)
        );
        assert!(rig.opened().is_empty() && restarted.opened().is_empty());
        assert_eq!(*rig.events.lock().unwrap(), ["row websearch_cancelled -"]);

        // Without private details.
        let rig = Rig::new();
        let id = rig.put(card.clone());
        let outcome = rig.answer(&owner(), &id, Choice::Cleaned).await.unwrap();
        assert!(matches!(outcome, Outcome::Opened { .. }));
        let opened = rig.opened();
        assert_eq!(opened.len(), 1);
        let q = sent_q(&opened[0]);
        for private in ["14 Elm Street", "Dana Reyes", "Zeta-9"] {
            assert!(!q.contains(private), "{q}");
        }
        assert!(rig.events.lock().unwrap()[0].starts_with("row websearch_opened clinic"));

        // As written: exactly the shown text, recorded as private.
        let rig = Rig::new();
        let id = rig.put(card);
        rig.answer(&owner(), &id, Choice::AsWritten).await.unwrap();
        assert_eq!(sent_q(&rig.opened()[0]), PROTECTED);
        assert_eq!(
            rig.events.lock().unwrap()[0],
            format!("row websearch_opened_private {PROTECTED}")
        );
    }

    // items.id=1087: what the record keeps of a search.
    #[test]
    fn the_record_keeps_every_other_word_as_sent() {
        for (sent, kept) in [
            (
                "card 4111-1111-1111-1111 and 5555555555554444 declined?",
                "card [card number] and [card number] declined?",
            ),
            (
                "  order number 4111111111111111  ",
                "  order number 4111111111111111  ",
            ),
            ("caf\u{e9} opening hours", "caf\u{e9} opening hours"),
            (
                "is password: Rm4!vexed9 safe",
                "is password: [password] safe",
            ),
        ] {
            assert_eq!(
                record_text(sent, high_risk::locate_all).as_deref(),
                Some(kept)
            );
        }
    }

    #[test]
    fn a_check_that_cannot_run_records_nothing() {
        let broken = |_: &str| -> Vec<high_risk::Hit> { panic!("no check") };
        assert_eq!(record_text("card 4111111111111111", broken), None);
        // A check that finds the same thing again after masking keeps nothing.
        let stubborn = |_: &str| {
            vec![high_risk::Hit {
                kind: high_risk::Kind::Pin,
                start: 0,
                end: 1,
            }]
        };
        assert_eq!(record_text("abc", stubborn), None);
    }

    #[tokio::test]
    async fn a_filter_error_offers_nothing_to_send() {
        let rig = Rig::new();
        let card = protected_card(&rig, &Fake(Err(CheckError::Failed))).await;
        assert_eq!(card, Some(Card::Notice(Notice::CheckFailed)));
        assert!(rig.opened().is_empty());
    }

    fn plain() -> Card {
        Card::offer(Checked::Plain("gold price".to_owned()), false)
    }

    #[tokio::test]
    async fn nothing_opens_without_approval_and_an_approval_works_once() {
        let rig = Rig::new();
        assert_eq!(
            rig.answer(&owner(), "made-up", Choice::Search).await,
            Err(WebSearchError::NotWaiting)
        );
        let id = rig.put(plain());
        assert!(rig.opened().is_empty());
        rig.answer(&owner(), &id, Choice::Search).await.unwrap();
        assert_eq!(
            rig.answer(&owner(), &id, Choice::Search).await,
            Err(WebSearchError::NotWaiting)
        );
        assert_eq!(rig.opened().len(), 1);
    }

    #[tokio::test]
    async fn disclosure_row_is_written_before_the_browser_opens() {
        let rig = Rig::new();
        let id = rig.put(plain());
        rig.answer(&owner(), &id, Choice::Search).await.unwrap();
        let events = rig.events.lock().unwrap().clone();
        assert_eq!(events[0], "row websearch_opened gold price");
        assert!(events[1].starts_with("open https://duckduckgo.com/?q=gold"));
    }

    #[tokio::test]
    async fn a_row_that_cannot_be_written_stops_the_open() {
        let mut rig = Rig::new();
        rig.log.fails = true;
        let id = rig.put(plain());
        assert_eq!(
            rig.answer(&owner(), &id, Choice::Search).await,
            Err(WebSearchError::RecordFailed)
        );
        assert!(rig.opened().is_empty());
    }

    #[tokio::test]
    async fn open_failure_is_reported() {
        let mut rig = Rig::new();
        rig.opener.fails = true;
        let id = rig.put(plain());
        assert_eq!(
            rig.answer(&owner(), &id, Choice::Search).await,
            Ok(Outcome::OpenFailed {
                query: "gold price".to_owned()
            })
        );
    }

    #[tokio::test]
    async fn local_only_and_unreadable_ceiling_open_nothing() {
        for (ceiling, error) in [
            (Some(ExternalAccess::LocalOnly), WebSearchError::LocalOnly),
            (None, WebSearchError::SettingUnreadable),
        ] {
            let mut rig = Rig::new();
            rig.sources.ceiling = ceiling;
            let id = rig.put(plain());
            assert_eq!(rig.answer(&owner(), &id, Choice::Search).await, Err(error));
            assert!(rig.opened().is_empty());
            assert!(rig.events.lock().unwrap().is_empty());
        }
    }

    /// An edit made while the setting is off, or cannot be read, becomes that line and
    /// no offer.
    #[tokio::test]
    async fn an_edit_under_local_only_or_an_unreadable_ceiling_offers_nothing() {
        for (ceiling, notice) in [
            (Some(ExternalAccess::LocalOnly), Notice::LocalOnly),
            (None, Notice::SettingUnreadable),
        ] {
            let mut rig = Rig::new();
            rig.sources.ceiling = ceiling;
            let id = rig.put(plain());
            let card = edit(
                &rig.store,
                &owner(),
                &id,
                "silver price",
                &rig.sources,
                &filter(),
            )
            .await;
            assert_eq!(card, Ok(Card::Notice(notice)));
            assert!(rig.opened().is_empty());
        }
    }

    #[tokio::test]
    async fn edited_query_is_rechecked_and_needs_new_approval() {
        let rig = Rig::new();
        let id = rig.put(plain());
        let edit_to = |id: String, text: &'static str| {
            let rig = &rig;
            async move { edit(&rig.store, &owner(), &id, text, &rig.sources, &filter()).await }
        };
        assert_eq!(
            edit_to(id.clone(), " \n ").await,
            Err(WebSearchError::Empty)
        );
        let card = edit_to(id.clone(), "clinic for Dana Reyes").await.unwrap();
        let Card::Offer {
            id: new_id,
            checked: Checked::Sensitive { .. },
            edited: true,
        } = card
        else {
            panic!("the edit is checked again: {card:?}");
        };
        assert!(rig.opened().is_empty(), "an edit opens nothing");
        // The old approval is gone; the new one needs its own button.
        assert_eq!(
            rig.answer(&owner(), &id, Choice::Search).await,
            Err(WebSearchError::NotWaiting)
        );
        assert_eq!(
            rig.answer(&owner(), &new_id, Choice::Search).await,
            Err(WebSearchError::NotWaiting)
        );
        assert_eq!(
            edit_to(id, "anything").await,
            Err(WebSearchError::NotWaiting)
        );
        rig.answer(&owner(), &new_id, Choice::Cleaned)
            .await
            .unwrap();
        assert_eq!(sent_q(&rig.opened()[0]), "clinic for a person");
    }

    #[test]
    fn web_search_code_logs_no_search_text() {
        // No log line in the module or its commands formats anything but a fixed
        // text or an error of the event channel.
        let files = [
            include_str!("address.rs"),
            include_str!("approval.rs"),
            include_str!("check.rs"),
            include_str!("detect.rs"),
            include_str!("intent.rs"),
            include_str!("open.rs"),
            include_str!("../../commands/web_search.rs"),
        ];
        let macros = [
            "log::error!(",
            "log::warn!(",
            "log::info!(",
            "log::debug!(",
            "log::trace!(",
        ];
        let mut seen = 0;
        for file in files {
            let production = &file[..file.find("#[cfg(test)]").unwrap_or(file.len())];
            assert!(!production.contains("println!") && !production.contains("dbg!("));
            for name in macros {
                for (at, _) in production.match_indices(name) {
                    // No log message of this module holds a parenthesis.
                    let call = &production
                        [at..at + name.len() + production[at + name.len()..].find(')').unwrap()];
                    seen += 1;
                    assert!(
                        !call.contains('{') || call.contains("card event could not be sent: {e}"),
                        "{call}"
                    );
                }
            }
        }
        assert!(seen >= 4, "the scan sees the module's log calls: {seen}");
    }
}
