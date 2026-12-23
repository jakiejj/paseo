//! `Offer` against `encodeConnectionOffer` in packages/protocol/src/connection-offer-wire.ts.
//! The TS goldens were produced by running that module with node on this checkout.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use paseo_relay::offer::Offer;
use serde_json::Value;

const PREFIX: &str = "paseo-rs://pair#offer=";

/// `encodeConnectionOffer(buildConnectionOffer({serverId:"hst_abc",
/// daemonPublicKeyB64:"AAECAw==", endpoint:"relay.paseo.sh:443", useTls:true,
/// minimumSecurityMode:"protected", invite:"inv_1"}))`, as JSON text.
const TS_OFFER_JSON_WITH_INVITE: &str = r#"{"v":2,"serverId":"hst_abc","daemonPublicKeyB64":"AAECAw==","relay":{"endpoint":"relay.paseo.sh:443","useTls":true},"minimumSecurityMode":"protected","invite":"inv_1"}"#;

/// The same offer without an invite and with `useTls: false`.
const TS_OFFER_JSON_NO_INVITE: &str = r#"{"v":2,"serverId":"hst_abc","daemonPublicKeyB64":"AAECAw==","relay":{"endpoint":"relay.paseo.sh:443","useTls":false},"minimumSecurityMode":"protected"}"#;

fn payload_text(url: &str) -> String {
    let encoded = url
        .strip_prefix(PREFIX)
        .expect("offer URL has the pair prefix");
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .expect("offer payload is unpadded base64url");
    String::from_utf8(bytes).expect("offer payload is UTF-8")
}

fn payload(url: &str) -> Value {
    serde_json::from_str(&payload_text(url)).expect("offer payload is JSON")
}

#[test]
fn url_is_pair_scheme_with_unpadded_base64url_payload() {
    let offer = Offer::new("hst_abc", "AAECAw==", "relay.paseo.sh:443", true, None);
    let url = offer.to_url();
    let encoded = url.strip_prefix(PREFIX).expect("pair prefix");
    assert!(!encoded.contains('='), "no padding: {encoded}");
    assert!(
        encoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "base64url alphabet only: {encoded}"
    );
}

#[test]
fn payload_matches_ts_encoding_apart_from_the_runtime_tag() {
    let with_invite = Offer::new(
        "hst_abc",
        "AAECAw==",
        "relay.paseo.sh:443",
        true,
        Some("inv_1"),
    );
    // `runtime` is the last field, so removing it leaves the TS text byte for byte.
    let text = payload_text(&with_invite.to_url());
    assert_eq!(
        text.replace(r#","runtime":"rs""#, ""),
        TS_OFFER_JSON_WITH_INVITE
    );

    let no_invite = Offer::new("hst_abc", "AAECAw==", "relay.paseo.sh:443", false, None);
    let text = payload_text(&no_invite.to_url());
    assert_eq!(
        text.replace(r#","runtime":"rs""#, ""),
        TS_OFFER_JSON_NO_INVITE
    );
}

#[test]
fn every_offer_is_protected_and_tagged_for_rs() {
    let offer = Offer::new("hst_abc", "AAECAw==", "relay.paseo.sh:443", true, None);
    let value = payload(&offer.to_url());
    assert_eq!(value["runtime"], "rs");
    assert_eq!(value["minimumSecurityMode"], "protected");
    assert_eq!(value["v"], 2);
}

#[test]
fn payload_passes_the_ts_offer_parser_rules() {
    // parseConnectionOffer: v 2 or 3, a non-empty serverId and key, relay.endpoint
    // a non-empty string, relay.useTls a boolean when present, minimumSecurityMode
    // "protected" when present, invite non-empty when present.
    let offer = Offer::new(
        "hst_abc",
        "AAECAw==",
        "relay.paseo.sh:443",
        false,
        Some("inv_1"),
    );
    let value = payload(&offer.to_url());
    assert!(value["v"] == 2);
    assert!(value["serverId"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(
        value["daemonPublicKeyB64"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert!(
        value["relay"]["endpoint"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert!(value["relay"]["useTls"].is_boolean());
    assert_eq!(value["minimumSecurityMode"], "protected");
    assert!(value["invite"].as_str().is_some_and(|s| !s.is_empty()));
}

#[test]
fn empty_invite_is_omitted_like_build_connection_offer() {
    let offer = Offer::new("hst_abc", "AAECAw==", "relay.paseo.sh:443", true, Some(""));
    assert!(payload(&offer.to_url()).get("invite").is_none());
}

#[test]
fn use_tls_false_is_written_not_dropped() {
    let offer = Offer::new("hst_abc", "AAECAw==", "relay.paseo.sh:443", false, None);
    assert_eq!(payload(&offer.to_url())["relay"]["useTls"], false);
}
