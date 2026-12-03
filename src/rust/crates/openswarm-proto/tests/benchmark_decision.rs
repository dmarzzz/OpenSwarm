use std::collections::{BTreeMap, BTreeSet};

use openswarm_proto::benchmark_decision::{
    self as decoder, Error, Input, Observed, Pins, ProfileVerdict,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const CORPUS: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../e2e/performance/contract/responses-corpus.jsonl"
));

#[test]
fn shared_raw_byte_corpus_has_identical_verdicts_and_canonical_hashes() {
    for line in CORPUS.lines() {
        let case: Value = serde_json::from_str(line).unwrap();
        let name = case["name"].as_str().unwrap();
        let mut body = hex::decode(case["body_hex"].as_str().unwrap()).unwrap();
        body.extend(std::iter::repeat_n(b' ', case["append_spaces"].as_u64().unwrap() as usize));
        let pins = Pins {
            requested_model: case["pins"]["requested_model"].as_str().unwrap(),
            served_model: case["pins"]["served_model"].as_str().unwrap(),
            max_decision_bytes: case["pins"]["max_decision_bytes"].as_u64().unwrap() as usize,
        };
        let input = match case["outcome"].as_str().unwrap() {
            "no-body" => Input::NoBody,
            "transport" => Input::TransportFailure,
            "complete" => Input::Complete {
                status: case["status"].as_u64().unwrap().try_into().unwrap(),
                body: &body,
            },
            _ => panic!("unrecognized corpus outcome"),
        };
        let result = decoder::decode(input, case["requested_model"].as_str().unwrap(), &pins);
        if let Some(reason) = case["expected"]["reason"].as_str() {
            assert_eq!(result.unwrap_err().code(), reason, "{name}");
        } else {
            let decision = result.unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(json!(decision.order()), case["expected"]["order"], "{name}");
            assert_eq!(
                hex::encode(decision.canonical_bytes()),
                case["expected"]["canonical_hex"],
                "{name}"
            );
            assert_eq!(
                hex::encode(decision.sha256()),
                case["expected"]["decision_sha256"],
                "{name}"
            );
        }
    }
    assert_eq!(
        hex::encode(Sha256::digest(CORPUS)),
        "876ee250f9b3a9861ae7b7308e6061e14067f31186dedc06fbb4cedb8eaedc6e"
    );
}

fn response(order: &[u8]) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "model": "served", "status": "completed",
        "output": [{"type": "message", "content": [{"type": "output_text",
            "text": serde_json::to_string(&json!({"order":order})).unwrap()}]}]
    }))
    .unwrap()
}

#[test]
fn seeded_permutations_keep_order_and_repeated_elements_never_pass() {
    let pins =
        Pins { requested_model: "requested", served_model: "served", max_decision_bytes: 4096 };
    let mut seed = 0x5a17_d31au64;
    for _ in 0..1000 {
        let mut order = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        for i in (1..10).rev() {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            order.swap(i, (seed % (i as u64 + 1)) as usize);
        }
        let body = response(&order);
        let actual =
            decoder::decode(Input::Complete { status: 200, body: &body }, "requested", &pins)
                .unwrap();
        assert_eq!(actual.order(), &order);
        order[0] = order[1];
        let body = response(&order);
        assert_eq!(
            decoder::decode(Input::Complete { status: 200, body: &body }, "requested", &pins),
            Err(Error::Schema)
        );
    }
}

#[test]
fn raw_byte_mutations_cannot_escape_the_fixed_decision_contract() {
    let pins =
        Pins { requested_model: "requested", served_model: "served", max_decision_bytes: 4096 };
    let original = response(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
    for at in 0..original.len() {
        for byte in [0, b'"', b'\\', b'[', b'}', 0xff] {
            let mut body = original.clone();
            body[at] = byte;
            if let Ok(decision) =
                decoder::decode(Input::Complete { status: 200, body: &body }, "requested", &pins)
            {
                let mut order = *decision.order();
                order.sort_unstable();
                assert_eq!(order, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
                assert_eq!(
                    decision.sha256(),
                    <[u8; 32]>::from(Sha256::digest(decision.canonical_bytes()))
                );
            }
        }
    }
}

#[test]
fn fixed_echo_profile_uses_shared_raw_cases_without_changing_decode_one() {
    let pins = Pins {
        requested_model: "fixture-request",
        served_model: "fixture-request",
        max_decision_bytes: 4096,
    };
    for line in
        include_str!("../../../../e2e/performance/contract/fixtures/echo-profile.jsonl").lines()
    {
        let row: Value = serde_json::from_str(line).unwrap();
        let body = hex::decode(row["body_hex"].as_str().unwrap()).unwrap();
        let result = decoder::decode_echo(
            Input::Complete { status: 200, body: &body },
            "fixture-request",
            &pins,
        );
        match row["reason"].as_str() {
            Some(reason) => assert_eq!(result.unwrap_err().code(), reason, "{}", row["name"]),
            None => assert_eq!(result.unwrap().order(), &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]),
        }
    }
}

#[test]
fn typed_profile_observations_are_independent_of_output_and_keep_error_precedence() {
    // Test-only conversion to common expectations; no product wire format is introduced.
    fn field<T>(value: Observed<T>, convert: impl FnOnce(T) -> Value) -> Value {
        match value {
            Observed::Value(value) => json!({"state":"value", "value":convert(value)}),
            Observed::Missing => json!({"state":"missing", "value":null}),
            Observed::Invalid => json!({"state":"invalid", "value":null}),
            Observed::Unavailable => json!({"state":"unavailable", "value":null}),
        }
    }

    let original = include_str!("../../../../e2e/performance/contract/fixtures/echo-profile.jsonl");
    assert_eq!(
        hex::encode(Sha256::digest(original)),
        "46cf7e5fc465ccb6e447bfda82d8867b451b65b064fa4f92eb16dea09a017a30"
    );
    let previous: BTreeMap<_, _> = original
        .lines()
        .map(|line| {
            let row: Value = serde_json::from_str(line).unwrap();
            (row["name"].as_str().unwrap().to_owned(), row)
        })
        .collect();
    let mut referenced = BTreeSet::new();
    let cases = include_str!(
        "../../../../e2e/performance/contract/fixtures/echo-profile-observation.jsonl"
    );
    assert_eq!(cases.lines().count(), 104);
    for line in cases.lines() {
        let row: Value = serde_json::from_str(line).unwrap();
        let name = row["name"].as_str().unwrap();
        let body_hex = if let Some(source) = row["source_profile_case"].as_str() {
            referenced.insert(source.to_owned());
            previous[source]["body_hex"].as_str().unwrap()
        } else {
            row["body_hex"].as_str().unwrap()
        };
        let mut body = hex::decode(body_hex).unwrap();
        body.extend(std::iter::repeat_n(b' ', row["append_spaces"].as_u64().unwrap() as usize));
        let pins = Pins {
            requested_model: row["pins"]["requested_model"].as_str().unwrap(),
            served_model: row["pins"]["served_model"].as_str().unwrap(),
            max_decision_bytes: row["pins"]["max_decision_bytes"].as_u64().unwrap() as usize,
        };
        let input = || match row["outcome"].as_str().unwrap() {
            "no-body" => Input::NoBody,
            "transport" => Input::TransportFailure,
            "complete" => Input::Complete {
                status: row["status"].as_u64().unwrap().try_into().unwrap(),
                body: &body,
            },
            _ => panic!("unknown input"),
        };
        let request = row["requested_model"].as_str().unwrap();
        let observation = decoder::observe_echo_profile(input(), request, &pins);
        let observed = json!({
            "verdict": match observation.verdict {
                ProfileVerdict::Match => "match", ProfileVerdict::Mismatch => "mismatch",
                ProfileVerdict::Unavailable(_) => "unavailable",
            },
            "why": observation.verdict.reason(),
            "served_tier": field(observation.served_tier, |v| json!(v.as_str())),
            "reasoning_tokens": field(observation.reasoning_tokens, |v| json!(v.get())),
            "effort_echo": field(observation.effort_echo, |v| json!(v.as_str())),
        });
        assert_eq!(observed, row["expected"], "{name}");
        assert_eq!(
            decoder::decode(input(), request, &pins).err().map(|e| e.code()),
            row["generic_reason"].as_str(),
            "{name}: generic"
        );
        assert_eq!(
            decoder::decode_echo(input(), request, &pins).err().map(|e| e.code()),
            row["echo_reason"].as_str(),
            "{name}: echo"
        );
        let debug = format!("{observation:?}");
        assert!(!debug.contains("unknown-secret"), "{name}");
        assert!(!debug.contains("private refusal text"), "{name}");
    }
    assert_eq!(referenced, previous.into_keys().collect());
}
