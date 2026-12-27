// items.id=263 U1: one short alias table from the words a proposal uses to the
// catalogued field names (block_data/personal_fact_fields.json, decisions.id=953),
// shared with the My Facts cards of items.id=961. A label that matches no alias is
// kept as the words given, trimmed. Pure.

/// The catalogued name, then the label words that mean it. Kept short on purpose:
/// a word that can mean two things ("work", "field", "location") is not here.
const ALIASES: &[(&str, &[&str])] = &[
    (
        "location_city",
        &[
            "city",
            "home city",
            "location city",
            "city i live in",
            "town",
            "home town",
            "hometown",
            "current city",
        ],
    ),
    (
        "job_title",
        &[
            "job title",
            "job",
            "occupation",
            "profession",
            "position",
            "role",
            "current job",
        ],
    ),
    (
        "employer",
        &[
            "employer",
            "company",
            "workplace",
            "current employer",
            "company i work for",
        ],
    ),
    ("industry", &["industry", "sector", "line of work"]),
];

/// The longest label kept, in characters. A longer one is not a label.
pub const MAX_LABEL_CHARS: usize = 80;

/// The form two labels compare in: lower case, `_` and `-` as spaces, one space
/// between words, no space at either end.
pub fn label_key(label: &str) -> String {
    label
        .to_lowercase()
        .replace(['_', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The catalogued name `label` stands for, or `label` itself, trimmed.
pub fn canonical(label: &str) -> String {
    let key = label_key(label);
    for (name, words) in ALIASES {
        if key == label_key(name) || words.contains(&key.as_str()) {
            return (*name).to_owned();
        }
    }
    label.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_words_name_the_catalogued_field_and_others_stay_as_given() {
        assert_eq!(canonical("City"), "location_city");
        assert_eq!(canonical("  home_city "), "location_city");
        assert_eq!(canonical("Job title"), "job_title");
        assert_eq!(canonical("job-title"), "job_title");
        assert_eq!(canonical("Company"), "employer");
        assert_eq!(canonical("industry"), "industry");
        assert_eq!(canonical("  Favourite colour "), "Favourite colour");
        // An ambiguous word is left alone.
        assert_eq!(canonical("work"), "work");
    }

    /// Every alias target is a catalogued field, so a proposal never invents one.
    #[test]
    fn every_alias_names_a_catalogued_field() {
        let catalogue: serde_json::Value = serde_json::from_str(include_str!(
            "../../../block_data/personal_fact_fields.json"
        ))
        .unwrap();
        let names: Vec<&str> = catalogue["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        for (name, _) in ALIASES {
            assert!(names.contains(name), "{name}");
        }
    }

    #[test]
    fn labels_compare_by_their_words() {
        assert_eq!(label_key("Date_of  Birth"), "date of birth");
        assert_eq!(label_key("date-of-birth"), label_key("Date of birth"));
    }
}
