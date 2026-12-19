#![cfg(test)]
//! Cross-repo conformance tests against `docs/premium-vectors.json` (#997).
//!
//! Ensures the on-chain 365-day annualized ceiling formula stays aligned with
//! the canonical test vectors shared with the backend quoting service.

use crate::types::{CreateProductParams, TriggerComparison, TriggerType};
use crate::{PolicyEngine, PolicyEngineClient};
use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Address, Env, String as SorobanString, Symbol,
};

const PREMIUM_VECTORS_JSON: &str = include_str!("../../../docs/premium-vectors.json");

struct PremiumVector {
    coverage_amount: i128,
    premium_rate_bps: u32,
    duration_days: u32,
    expected_premium: i128,
    legacy_30d_premium: i128,
}

fn extract_str_or_num<'a>(block: &'a str, key: &str) -> &'a str {
    let needle = alloc::format!("\"{}\":", key);
    let idx = block.find(&needle).expect("vector key missing");
    let rest = block[idx + needle.len()..].trim_start();
    if let Some(after_quote) = rest.strip_prefix('"') {
        let end = after_quote.find('"').expect("unterminated string");
        &after_quote[..end]
    } else {
        let end = rest
            .find(|c: char| c == ',' || c == '\n' || c == '}' || c.is_whitespace())
            .unwrap_or(rest.len());
        &rest[..end]
    }
}

fn parse_vectors() -> alloc::vec::Vec<PremiumVector> {
    let vectors_start = PREMIUM_VECTORS_JSON
        .find("\"vectors\":")
        .expect("missing vectors section");
    let array_slice = &PREMIUM_VECTORS_JSON[vectors_start..];
    let mut out = alloc::vec::Vec::new();
    let mut pos = 0usize;
    while let Some(open_rel) = array_slice[pos..].find('{') {
        let open = pos + open_rel;
        let close_rel = array_slice[open..]
            .find('}')
            .expect("unclosed vector object");
        let block = &array_slice[open..open + close_rel + 1];
        out.push(PremiumVector {
            coverage_amount: extract_str_or_num(block, "coverage_amount")
                .parse()
                .expect("invalid coverage_amount"),
            premium_rate_bps: extract_str_or_num(block, "premium_rate_bps")
                .parse()
                .expect("invalid premium_rate_bps"),
            duration_days: extract_str_or_num(block, "duration_days")
                .parse()
                .expect("invalid duration_days"),
            expected_premium: extract_str_or_num(block, "expected_premium")
                .parse()
                .expect("invalid expected_premium"),
            legacy_30d_premium: extract_str_or_num(block, "legacy_30d_premium")
                .parse()
                .expect("invalid legacy_30d_premium"),
        });
        pos = open + close_rel + 1;
    }
    assert!(
        !out.is_empty(),
        "docs/premium-vectors.json must define vectors"
    );
    out
}

#[test]
fn contract_premium_matches_shared_365_day_vectors() {
    let vectors = parse_vectors();
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(1_000_000);

    let admin = Address::generate(&env);
    let oracle = Address::generate(&env);
    let usdc = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let pe_id = env.register(PolicyEngine, ());
    let pe = PolicyEngineClient::new(&env, &pe_id);
    pe.initialize(&admin, &usdc, &oracle);

    for (i, v) in vectors.iter().enumerate() {
        let quoted =
            pe.calculate_premium(&v.coverage_amount, &v.premium_rate_bps, &v.duration_days);
        assert_eq!(quoted, v.expected_premium);
        assert_ne!(quoted, v.legacy_30d_premium);

        let pid = pe.create_product(
            &admin,
            &CreateProductParams {
                name: SorobanString::from_str(&env, &alloc::format!("vec_product_{}", i)),
                category: symbol_short!("crop"),
                oracle_key: symbol_short!("kis2606"),
                trigger_type: TriggerType::Threshold,
                oracle_data_type: symbol_short!("weather"),
                trigger_threshold: 50_000_000,
                trigger_comparison: TriggerComparison::LessThan,
                coverage_min: 100_000_000,
                coverage_max: 1_000_000_000_000,
                premium_rate_bps: v.premium_rate_bps,
                max_duration_days: 1000,
                expected_token: usdc.clone(),
            },
        );

        let buyer = Address::generate(&env);
        StellarAssetClient::new(&env, &usdc).mint(&buyer, &v.expected_premium);
        let key_str = alloc::format!("k{:?}00a", (i as u32) + 1);
        let pol_id = pe.buy_policy(
            &buyer,
            &pid,
            &v.coverage_amount,
            &v.duration_days,
            &Symbol::new(&env, &key_str),
            &usdc,
        );
        let policy = pe.get_policy(&pol_id);
        assert_eq!(policy.premium_paid, v.expected_premium);
    }
}
