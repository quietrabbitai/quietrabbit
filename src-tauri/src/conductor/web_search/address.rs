//! items.id=939: the one address a web search opens. `search_address` is the only
//! producer of it, and it takes nothing but the approved text, so no input can
//! change the scheme, the host or the path (decisions.id=1007).

use reqwest::Url;

/// The longest search text, in characters.
pub const MAX_QUERY_CHARS: usize = 500;

const BASE: &str = "https://duckduckgo.com/";
const HOST: &str = "duckduckgo.com";

/// Why there is no address. Carries no text: the query is never in an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum QueryError {
    #[error("web_search_empty")]
    Empty,
    #[error("web_search_too_long")]
    TooLong,
    #[error("web_search_bad_address")]
    BadAddress,
}

/// One line of plain text: control characters and runs of white space become one
/// space, and the characters that reorder or hide text are removed, so what the
/// card shows is what is sent.
pub fn normalize(text: &str) -> String {
    text.chars()
        .filter(|c| !is_hidden(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

/// `normalize`, then refuse an empty or over-long search.
pub fn clean_query(text: &str) -> Result<String, QueryError> {
    let query = normalize(text);
    if query.is_empty() {
        return Err(QueryError::Empty);
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(QueryError::TooLong);
    }
    Ok(query)
}

/// The DuckDuckGo address for `approved`, which must already be clean (the text
/// the user saw). The result is parsed again and checked before it is returned.
pub fn search_address(approved: &str) -> Result<String, QueryError> {
    if clean_query(approved)? != approved {
        return Err(QueryError::BadAddress);
    }
    let mut url = Url::parse(BASE).map_err(|_| QueryError::BadAddress)?;
    url.query_pairs_mut().append_pair("q", approved);
    let address = url.to_string();
    check_address(&address, approved)?;
    Ok(address)
}

/// https, exactly duckduckgo.com, no port, account or fragment, path "/", and
/// one pair: q, equal to the approved text.
fn check_address(address: &str, approved: &str) -> Result<(), QueryError> {
    let url = Url::parse(address).map_err(|_| QueryError::BadAddress)?;
    let pairs: Vec<_> = url.query_pairs().collect();
    let ok = url.scheme() == "https"
        && url.host_str() == Some(HOST)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.path() == "/"
        && pairs.len() == 1
        && pairs[0].0 == "q"
        && pairs[0].1 == approved;
    if ok {
        Ok(())
    } else {
        Err(QueryError::BadAddress)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_is_only_duckduckgo_with_one_q() {
        for hostile in [
            "cats &t=x",
            "a#b",
            "?q=other",
            "@evil.com/x",
            "https://evil.com/",
            "//evil.com",
            "100%25 sure",
            "a+b = c",
            "\u{6771}\u{4eac} \u{5929}\u{6c17}",
            "-rf --help",
            "a;b&q=2",
        ] {
            let address = search_address(hostile).unwrap();
            assert!(
                address.starts_with("https://duckduckgo.com/?q="),
                "{address}"
            );
            let url = Url::parse(&address).unwrap();
            let pairs: Vec<_> = url.query_pairs().collect();
            assert_eq!(pairs.len(), 1, "{hostile}");
            assert_eq!(pairs[0].1, hostile);
            assert_eq!(url.host_str(), Some("duckduckgo.com"));
            assert_eq!(url.fragment(), None);
        }
    }

    #[test]
    fn an_address_that_is_not_exactly_ours_is_refused() {
        for bad in [
            "http://duckduckgo.com/?q=a",
            "https://duckduckgo.com.evil.com/?q=a",
            "https://duckduckgo.com:8443/?q=a",
            "https://u@duckduckgo.com/?q=a",
            "https://duckduckgo.com/x?q=a",
            "https://duckduckgo.com/?q=a#f",
            "https://duckduckgo.com/?q=a&t=x",
            "https://duckduckgo.com/?t=a",
            "https://duckduckgo.com/?q=b",
        ] {
            assert_eq!(
                check_address(bad, "a"),
                Err(QueryError::BadAddress),
                "{bad}"
            );
        }
    }

    #[test]
    fn unclean_text_is_refused_not_silently_changed() {
        assert_eq!(search_address("a\nb"), Err(QueryError::BadAddress));
        assert_eq!(search_address("  a "), Err(QueryError::BadAddress));
        assert_eq!(normalize("a\r\n\tb\u{202e}c\u{0} "), "a bc");
        assert_eq!(clean_query(" \n "), Err(QueryError::Empty));
        assert_eq!(clean_query(&"x".repeat(501)), Err(QueryError::TooLong));
        assert!(clean_query(&"\u{e9}".repeat(500)).is_ok());
    }
}
