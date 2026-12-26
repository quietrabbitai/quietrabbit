// items.id=939: the real Privacy Filter classifier of the web search check, with
// no filter to use. It must say so; an empty result would offer the search
// unchecked. A target of its own, so no other test can have loaded the model.

use quietrabbit_lib::conductor::web_search::check::{check, CheckError, PrivacyFilterClassifier};

#[tokio::test]
async fn without_the_filter_nothing_is_offered() {
    // An empty data root holds no model, so none loads in a build that has the
    // library; a build without it has no filter at all. The override would name
    // a model outside the root.
    let root = tempfile::tempdir().expect("temp dir");
    std::env::remove_var(quietrabbit_lib::privacy_model::paths::ENV_OVERRIDE);
    quietrabbit_lib::providers::utils::set_data_root(root.path().to_owned());

    assert_eq!(
        check("weather tomorrow", &[], &PrivacyFilterClassifier).await,
        Err(CheckError::NotReady)
    );
}
