use gateway_fleet_kit::credential_field_candidates;
use serde_json::Value;

#[test]
fn credential_candidates_match_shared_synthetic_vectors() {
    let vectors: Value =
        serde_json::from_str(include_str!("../fixtures/credential-split-vectors.json")).unwrap();
    let cases = vectors["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let fields = case["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        let expected = case["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|candidate| {
                candidate
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|value| value.as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let candidates = credential_field_candidates(&fields.join("----"));
        assert_eq!(candidates, expected, "{name}");
        assert!(
            candidates.iter().any(|candidate| candidate == &fields),
            "{name}"
        );
    }
}
