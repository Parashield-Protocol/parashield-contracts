//! Product lifecycle: `Active ⇄ Paused`, and `Deprecated` as a terminal state
//! whose event names everything it released (issues #990, #991).
#![cfg(test)]

extern crate std;

use soroban_sdk::{
    symbol_short,
    testutils::{Address as _, Events as _},
    token, Address, Env, String, Symbol, TryFromVal, TryIntoVal, Val,
};

use crate::{
    CreateProductParams, Error, PolicyEngine, PolicyEngineClient, ProductDeprecated, ProductStatus,
    ProductUnpaused, StorageKey, TriggerComparison, TriggerType,
};

struct World {
    env: Env,
    client: PolicyEngineClient<'static>,
    admin: Address,
    user: Address,
    usdc: Address,
}

fn setup() -> World {
    let env = Env::default();
    env.mock_all_auths();
    let admin = Address::generate(&env);
    let user = Address::generate(&env);
    let usdc = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let id = env.register(PolicyEngine, ());
    let client = PolicyEngineClient::new(&env, &id);
    // Fund first: `initialize` probes the token with a 1-stroop self-transfer,
    // which fails while the contract holds no balance.
    let minter = token::StellarAssetClient::new(&env, &usdc);
    minter.mint(&user, &100_000_000_000);
    minter.mint(&id, &10_000_000_000_000);
    client.initialize(&admin, &usdc, &Address::generate(&env));
    World {
        env,
        client,
        admin,
        user,
        usdc,
    }
}

fn params(w: &World, name: &str) -> CreateProductParams {
    CreateProductParams {
        name: String::from_str(&w.env, name),
        category: symbol_short!("crop"),
        oracle_key: symbol_short!("kis2606"),
        expected_token: w.usdc.clone(),
        trigger_type: TriggerType::Threshold,
        oracle_data_type: symbol_short!("weather"),
        trigger_threshold: 500_000_000,
        trigger_comparison: TriggerComparison::LessThan,
        coverage_min: 1_000_000_000,
        coverage_max: 1_000_000_000_000,
        premium_rate_bps: 300,
        max_duration_days: 90,
    }
}

/// Payload of the last event published under `topic`, if any. Only events of
/// the most recent contract call are visible.
fn event_payload<T: TryFromVal<Env, Val>>(env: &Env, topic: &str) -> Option<T> {
    let topic = Symbol::new(env, topic);
    env.events()
        .all()
        .iter()
        .rfind(|(_, topics, _)| {
            topics
                .first()
                .and_then(|t| Symbol::try_from_val(env, &t).ok())
                == Some(topic.clone())
        })
        .and_then(|(_, _, data)| data.try_into_val(env).ok())
}

// ── #990: ProductDeprecated payload ───────────────────────────────────────────

#[test]
fn deprecate_emits_released_name_and_oracle_key() {
    let w = setup();
    let id = w.client.create_product(&w.admin, &params(&w, "Crop – Kisumu"));

    w.client.deprecate_product(&w.admin, &id);

    assert_eq!(
        event_payload::<ProductDeprecated>(&w.env, "product_deprecated"),
        Some(ProductDeprecated {
            product_id: id,
            name: String::from_str(&w.env, "Crop – Kisumu"),
            category: symbol_short!("crop"),
            oracle_key: symbol_short!("kis2606"),
        })
    );
}

/// A repeat would delete the successor's slot while announcing it as freed.
#[test]
fn deprecating_twice_is_rejected_and_leaves_successor_intact() {
    let w = setup();
    let original = w.client.create_product(&w.admin, &params(&w, "crop"));
    w.client.deprecate_product(&w.admin, &original);
    let successor = w.client.create_product(&w.admin, &params(&w, "crop"));

    assert_eq!(
        w.client.try_deprecate_product(&w.admin, &original),
        Err(Ok(Error::ProductNotActive.into()))
    );
    assert_eq!(
        w.client.try_create_product(&w.admin, &params(&w, "other")),
        Err(Ok(Error::DuplicateProductKey.into())),
        "the successor must still own the oracle key"
    );
    assert_eq!(
        w.client.get_product(&successor).status,
        ProductStatus::Active
    );
}

#[test]
fn paused_product_can_be_deprecated() {
    let w = setup();
    let id = w.client.create_product(&w.admin, &params(&w, "crop"));
    w.client.pause_product(&w.admin, &id);
    w.client.deprecate_product(&w.admin, &id);
    assert_eq!(
        w.client.get_product(&id).status,
        ProductStatus::Deprecated
    );
}

// ── #991: unpause_product ─────────────────────────────────────────────────────

#[test]
fn unpause_restores_sales() {
    let w = setup();
    let id = w.client.create_product(&w.admin, &params(&w, "crop"));
    let buy = || {
        w.client.try_buy_policy(
            &w.user,
            &id,
            &5_000_000_000,
            &30,
            &symbol_short!("kis2606"),
            &w.usdc,
        )
    };

    w.client.pause_product(&w.admin, &id);
    assert_eq!(buy(), Err(Ok(Error::ProductNotActive.into())));
    assert!(w.client.get_active_products().is_empty());

    w.client.unpause_product(&w.admin, &id);
    assert_eq!(
        event_payload::<ProductUnpaused>(&w.env, "product_unpaused"),
        Some(ProductUnpaused { product_id: id })
    );
    assert_eq!(w.client.get_product(&id).status, ProductStatus::Active);
    assert_eq!(
        w.client.get_active_products(),
        soroban_sdk::vec![&w.env, id]
    );
    assert!(buy().is_ok());
}

#[test]
fn unpause_requires_admin() {
    let w = setup();
    let id = w.client.create_product(&w.admin, &params(&w, "crop"));
    w.client.pause_product(&w.admin, &id);
    assert_eq!(
        w.client.try_unpause_product(&w.user, &id),
        Err(Ok(Error::Unauthorized.into()))
    );
}

#[test]
fn unpause_rejects_products_that_are_not_paused() {
    let w = setup();
    let id = w.client.create_product(&w.admin, &params(&w, "crop"));
    assert_eq!(
        w.client.try_unpause_product(&w.admin, &id),
        Err(Ok(Error::InvalidInput.into()))
    );
    w.client.deprecate_product(&w.admin, &id);
    assert_eq!(
        w.client.try_unpause_product(&w.admin, &id),
        Err(Ok(Error::InvalidInput.into()))
    );
}

/// Pausing must not be a back door out of `Deprecated`.
#[test]
fn deprecated_product_cannot_be_paused() {
    let w = setup();
    let id = w.client.create_product(&w.admin, &params(&w, "crop"));
    w.client.deprecate_product(&w.admin, &id);
    assert_eq!(
        w.client.try_pause_product(&w.admin, &id),
        Err(Ok(Error::ProductNotActive.into()))
    );
}

/// Older versions could store a deprecated product as `Paused`. Such a record
/// must not be revived over the successor that now owns its oracle key.
#[test]
fn unpause_rejects_product_whose_slot_was_taken() {
    let w = setup();
    let original = w.client.create_product(&w.admin, &params(&w, "crop"));
    w.client.deprecate_product(&w.admin, &original);
    w.client.create_product(&w.admin, &params(&w, "crop"));

    let mut product = w.client.get_product(&original);
    product.status = ProductStatus::Paused;
    w.env.as_contract(&w.client.address, || {
        w.env
            .storage()
            .persistent()
            .set(&StorageKey::Product(original), &product);
    });

    assert_eq!(
        w.client.try_unpause_product(&w.admin, &original),
        Err(Ok(Error::DuplicateProductKey.into()))
    );
}
