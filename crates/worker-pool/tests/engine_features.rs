use companion_protocol::BrowserEngine;
use worker_pool::{ChromiumWorkerFactory, EngineFeature, EngineFeatureSupport, WorkerFactory};

#[test]
fn feature_support_distinguishes_engine_specific_options() {
    let chromium = EngineFeatureSupport::for_engine(BrowserEngine::Chromium);
    let firefox = EngineFeatureSupport::for_engine(BrowserEngine::Firefox);
    assert_eq!(chromium.features, EngineFeature::ALL);
    assert_eq!(
        firefox.features,
        &[
            EngineFeature::ViewportScreenshot,
            EngineFeature::FullPageScreenshot,
            EngineFeature::ClippedScreenshot,
            EngineFeature::HttpOnlyCookieWrite,
            EngineFeature::HttpOnlyCookieDelete,
            EngineFeature::EmulatedMedia,
            EngineFeature::NetworkQuiet,
            EngineFeature::JavaScriptEvaluation,
        ]
    );
    assert!(EngineFeatureSupport::for_engine(BrowserEngine::WebKit)
        .features
        .is_empty());
    assert!(chromium
        .capabilities()
        .contains(&"engine:chromium:captureScreenshot.fullPage".into()));
    assert!(firefox
        .capabilities()
        .iter()
        .any(|name| name.contains("httpOnly")));
}

#[test]
fn chromium_factory_reports_support_without_launching_a_browser() {
    let factory = ChromiumWorkerFactory::new(config::BrowserConfig::default());
    assert_eq!(
        factory.engine_feature_support(),
        vec![EngineFeatureSupport::for_engine(BrowserEngine::Chromium)]
    );
}

#[test]
fn every_implemented_engine_partitions_features_and_incompatibilities() {
    for support in EngineFeatureSupport::IMPLEMENTATIONS {
        for item in support.incompatibilities() {
            assert!(
                !item.reason.trim().is_empty(),
                "{} incompatibility for {:?} must carry a non-empty reason",
                support.engine_name(),
                item.feature
            );
        }
        for feature in EngineFeature::ALL {
            let supported = support.features.contains(feature);
            let incompatible = support.incompatibility(*feature);
            assert_ne!(
                supported,
                incompatible.is_some(),
                "{} feature {:?} must be exclusively supported or incompatible (supported={supported}, incompatible={incompatible:?})",
                support.engine_name(),
                feature
            );
        }
    }

    let chromium = EngineFeatureSupport::for_engine(BrowserEngine::Chromium);
    assert!(chromium.incompatibilities().is_empty());

    let firefox = EngineFeatureSupport::for_engine(BrowserEngine::Firefox);
    let focus_incompatibility = firefox
        .incompatibility(EngineFeature::FocusEmulation)
        .expect("Firefox must record FocusEmulation incompatibility");
    assert!(
        focus_incompatibility.reason.contains("WebDriver BiDi"),
        "unexpected reason: {}",
        focus_incompatibility.reason
    );
}
