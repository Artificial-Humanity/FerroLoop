//! The live-switch effort check with fake catalogs: `low`, `medium` and `high` pass as before;
//! another effort needs the catalog and the CLI adapter; the check never calls or waits for a
//! catalog adapter. The HTTP handler tests are in `lib.rs` (`live_switch_*`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fl_core::VendorAdapterError;
use fl_core::vendor_adapter::{
    Adapter, AdapterDescriptor, Catalog, CatalogContext, ColourToken, VendorCatalog,
};

use super::*;
use crate::vendors_api::{At, CatalogCache, CatalogInputs};

/// A made-up vendor with no CLI adapter.
const NO_CLI_VENDOR: &str = "quillfast";

/// A vendor whose CLI adapter accepts any plain token.
const ANY_TOKEN_VENDOR: &str = "claude";

/// A vendor whose CLI adapter refuses every effort.
const NO_EFFORT_VENDOR: &str = "grok";

/// `wide` takes five efforts, `narrow` three, `flat` none.
const MODELS: &[(&str, &[&str])] = &[
    ("wide", &["low", "medium", "high", "xhigh", "max"]),
    ("narrow", &["low", "medium", "high"]),
    ("flat", &[]),
];

fn seeded(vendor: &str) -> CatalogCache {
    let cache = CatalogCache::default();
    cache.seed(vendor, test_catalog(MODELS), At::now());
    cache
}

const OLD: &str = "thinking_level must be one of low, medium, high";

#[test]
fn normalisation_is_the_old_one_and_lets_a_plain_token_wait_for_the_vendor() {
    assert_eq!(normalize_live_effort(" HIGH ").unwrap(), "high");
    assert_eq!(normalize_live_effort("high\n").unwrap(), "high");
    assert_eq!(normalize_live_effort(" XHigh ").unwrap(), "xhigh");
    for bad in ["", "   ", "-high", "two words", &"x".repeat(65), "hi;gh"] {
        assert_eq!(normalize_live_effort(bad).unwrap_err(), OLD, "{bad:?}");
    }
    assert_eq!(fixed_refusal(), OLD);
    assert!(is_fixed_effort("medium"));
    assert!(!is_fixed_effort("xhigh"));
}

#[test]
fn low_medium_high_pass_for_any_vendor_model_and_catalog() {
    for vendor in [NO_CLI_VENDOR, ANY_TOKEN_VENDOR, NO_EFFORT_VENDOR] {
        let cache = seeded(vendor);
        for model in ["wide", "flat", "custom"] {
            for effort in LIVE_SWITCH_EFFORTS {
                assert_eq!(
                    check_live_effort(&cache, vendor, model, effort),
                    Ok(()),
                    "{vendor} {model} {effort}"
                );
            }
        }
    }
}

#[test]
fn another_effort_needs_the_catalog_and_the_cli_adapter() {
    let any = seeded(ANY_TOKEN_VENDOR);
    assert_eq!(
        check_live_effort(&any, ANY_TOKEN_VENDOR, "wide", "xhigh"),
        Ok(())
    );
    assert_eq!(
        check_live_effort(&any, ANY_TOKEN_VENDOR, "WIDE[1m]", "max"),
        Ok(())
    );
    // The catalog does not list it for the model: the allowed list for a listed model.
    assert_eq!(
        check_live_effort(&any, ANY_TOKEN_VENDOR, "narrow", "xhigh").unwrap_err(),
        "thinking_level `xhigh` is not an effort of model `narrow`; allowed: low, medium, high"
    );
    // A model the catalog does not list: the text from before, though the adapter accepts it.
    assert_eq!(
        check_live_effort(&any, ANY_TOKEN_VENDOR, "custom", "xhigh").unwrap_err(),
        OLD
    );
    // The catalog lists it but the CLI adapter refuses every effort.
    let none = seeded(NO_EFFORT_VENDOR);
    assert_eq!(
        check_live_effort(&none, NO_EFFORT_VENDOR, "wide", "xhigh").unwrap_err(),
        "thinking_level `xhigh` is not an effort of model `wide`; allowed: low, medium, high"
    );
    // No CLI adapter: the rule from before.
    let no_cli = seeded(NO_CLI_VENDOR);
    assert_eq!(
        check_live_effort(&no_cli, NO_CLI_VENDOR, "wide", "xhigh").unwrap_err(),
        OLD
    );
}

/// A catalog adapter for [`ANY_TOKEN_VENDOR`] that counts its calls and can hold a call until
/// it is released.
struct Counting {
    calls: AtomicUsize,
    hold: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl std::fmt::Debug for Counting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Counting")
    }
}

impl Adapter for Counting {
    fn vendor_id(&self) -> &'static str {
        ANY_TOKEN_VENDOR
    }
}

impl Catalog for Counting {
    fn descriptor(&self) -> AdapterDescriptor {
        AdapterDescriptor {
            label: "Fake".into(),
            colour: ColourToken::Teal,
        }
    }

    fn built_in(&self) -> VendorCatalog {
        test_catalog(&[("narrow", &["low", "medium", "high"])])
    }

    fn catalog(&self, _cx: &CatalogContext<'_>) -> Result<VendorCatalog, VendorAdapterError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(release) = self.hold.lock().unwrap().take() {
            let _ = release.recv();
        }
        Ok(test_catalog(MODELS))
    }
}

#[test]
fn the_check_does_not_wait_for_a_call_in_flight() {
    let (release, hold) = std::sync::mpsc::channel();
    let adapter = Arc::new(Counting {
        calls: AtomicUsize::new(0),
        hold: Mutex::new(Some(hold)),
    });
    let cache = Arc::new(CatalogCache::with_wait(Duration::from_millis(20)));
    let inputs = CatalogInputs {
        home: None,
        read_env: false,
    };
    // The first read gets the built-in answer after its short wait; the call stays in flight.
    let served = cache
        .serve(adapter.clone(), inputs, At::now(), false)
        .unwrap();
    assert!(served.stale);
    assert!(!cache.wait_idle(ANY_TOKEN_VENDOR, Duration::from_millis(1)));

    let started = Instant::now();
    let refused = check_live_effort(&cache, ANY_TOKEN_VENDOR, "wide", "xhigh");
    assert!(started.elapsed() < Duration::from_secs(1));
    // No good answer is cached yet, and no catalog adapter is registered: the old rule.
    assert_eq!(refused.unwrap_err(), OLD);

    release.send(()).unwrap();
    assert!(cache.wait_idle(ANY_TOKEN_VENDOR, Duration::from_secs(5)));
    assert_eq!(
        check_live_effort(&cache, ANY_TOKEN_VENDOR, "wide", "xhigh"),
        Ok(())
    );
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
}
