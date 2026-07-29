// SPDX-License-Identifier: MPL-2.0

//! Provides localization support for this crate.

use std::sync::LazyLock;

use i18n_embed::{
    DefaultLocalizer, LanguageLoader, Localizer,
    fluent::{FluentLanguageLoader, fluent_language_loader},
    unic_langid::LanguageIdentifier,
};
use rust_embed::RustEmbed;

use crate::domain::{ObservedOutput, OutputKind};

/// Applies the requested language(s) to requested translations from the `fl!()` macro.
pub fn init(requested_languages: &[LanguageIdentifier]) {
    if let Err(why) = localizer().select(requested_languages) {
        eprintln!("error while loading fluent localizations: {why}");
    }
}

// Get the `Localizer` to be used for localizing this library.
#[must_use]
pub fn localizer() -> Box<dyn Localizer> {
    Box::from(DefaultLocalizer::new(&*LANGUAGE_LOADER, &Localizations))
}

#[derive(RustEmbed)]
#[folder = "i18n/"]
struct Localizations;

pub static LANGUAGE_LOADER: LazyLock<FluentLanguageLoader> = LazyLock::new(|| {
    let loader: FluentLanguageLoader = fluent_language_loader!();

    loader
        .load_fallback_language(&Localizations)
        .expect("Error while loading fallback language");

    loader
});

/// Returns the localized user-facing label for an output.
#[must_use]
pub fn output_name(output: &ObservedOutput) -> String {
    if output.kind == OutputKind::Internal {
        return crate::fl!("laptop-display");
    }
    let Some(make) = output.identity.make.as_deref() else {
        return output.display_name.clone();
    };
    let commercial_name = manufacturer_name(make);
    if commercial_name == make {
        return output.display_name.clone();
    }
    let description = output.display_name.trim_start();
    if let Some(prefix) = description.get(..make.len())
        && prefix.eq_ignore_ascii_case(make)
    {
        let suffix = description.get(make.len()..).unwrap_or_default();
        return format!("{commercial_name}{suffix}");
    }
    output.display_name.clone()
}

/// Returns the commercial manufacturer and model without connector information.
#[must_use]
pub fn manufacturer_model_name(output: &ObservedOutput) -> Option<String> {
    let make = output
        .identity
        .make
        .as_deref()
        .map(str::trim)
        .filter(|make| !make.is_empty())
        .map(manufacturer_name);
    let model = output
        .identity
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty());
    match (make, model) {
        (Some(make), Some(model)) => Some(format!("{make} - {model}")),
        (Some(make), None) => Some(make.to_string()),
        (None, Some(model)) => Some(model.to_string()),
        (None, None) => None,
    }
}

/// Returns a known commercial brand without altering the EDID identity.
#[must_use]
pub fn manufacturer_name(make: &str) -> &str {
    let make = make.trim();
    let key: String = make
        .chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    if key.starts_with("acer") {
        "Acer"
    } else if key.starts_with("samsung") {
        "Samsung"
    } else if key.starts_with("goldstar") || key.starts_with("lgelectronics") || key == "lg" {
        "LG"
    } else if key.starts_with("dell") {
        "Dell"
    } else if key.starts_with("hewlettpackard") || key == "hp" || key.starts_with("hpinc") {
        "HP"
    } else if key.starts_with("asustek") || key.starts_with("asus") {
        "ASUS"
    } else if key.starts_with("lenovo") {
        "Lenovo"
    } else if key.starts_with("philips") {
        "Philips"
    } else if key.starts_with("benq") {
        "BenQ"
    } else if key.starts_with("viewsonic") {
        "ViewSonic"
    } else {
        make
    }
}

/// Request a localized string by ID from the i18n/ directory.
#[macro_export]
macro_rules! fl {
    ($message_id:literal) => {{
        i18n_embed_fl::fl!($crate::i18n::LANGUAGE_LOADER, $message_id)
    }};

    ($message_id:literal, $($args:expr),*) => {{
        i18n_embed_fl::fl!($crate::i18n::LANGUAGE_LOADER, $message_id, $($args), *)
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::OutputId;
    use crate::test_support::snapshot;

    #[test]
    fn internal_output_uses_localized_laptop_name() {
        let snapshot = snapshot(2);
        assert_eq!(
            output_name(&snapshot.outputs[&OutputId(1)]),
            "Laptop display"
        );
    }

    #[test]
    fn external_output_preserves_compositor_name() {
        let snapshot = snapshot(2);
        assert_eq!(
            output_name(&snapshot.outputs[&OutputId(2)]),
            "External display 1"
        );
    }

    #[test]
    fn known_manufacturers_use_commercial_names() {
        for (legal_name, commercial_name) in [
            ("Acer Technologies", "Acer"),
            ("Samsung Electric Company", "Samsung"),
            ("Goldstar Company Ltd", "LG"),
            ("Dell Inc.", "Dell"),
            ("Hewlett Packard", "HP"),
            ("ASUSTek COMPUTER INC.", "ASUS"),
            ("Lenovo Group Limited", "Lenovo"),
            ("Philips Consumer Electronics Company", "Philips"),
            ("BenQ Corporation", "BenQ"),
            ("ViewSonic Corporation", "ViewSonic"),
        ] {
            assert_eq!(manufacturer_name(legal_name), commercial_name);
        }
    }

    #[test]
    fn unknown_manufacturer_is_preserved() {
        assert_eq!(
            manufacturer_name("Acme Displays Ltd."),
            "Acme Displays Ltd."
        );
    }

    #[test]
    fn external_output_replaces_only_the_manufacturer_prefix() {
        let mut snapshot = snapshot(2);
        let output = snapshot.outputs.get_mut(&OutputId(2)).unwrap();
        output.identity.make = Some("Samsung Electric Company".into());
        output.display_name = "Samsung Electric Company Odyssey G8".into();
        assert_eq!(output_name(output), "Samsung Odyssey G8");
        assert_eq!(
            output.identity.make.as_deref(),
            Some("Samsung Electric Company")
        );
    }

    #[test]
    fn manufacturer_and_model_name_never_uses_the_connector_description() {
        let mut snapshot = snapshot(2);
        let output = snapshot.outputs.get_mut(&OutputId(2)).unwrap();
        output.identity.make = Some("Samsung Electric Company".into());
        output.identity.model = Some("SyncMaster".into());
        output.display_name = "Samsung Electric Company - SyncMaster - DP-4".into();

        assert_eq!(
            manufacturer_model_name(output).as_deref(),
            Some("Samsung - SyncMaster")
        );
    }

    #[test]
    fn manufacturer_and_model_name_uses_available_edid_fields() {
        let mut snapshot = snapshot(1);
        let output = snapshot.outputs.get_mut(&OutputId(1)).unwrap();
        output.identity.make = Some("Acer Technologies".into());
        output.identity.model = None;
        assert_eq!(manufacturer_model_name(output).as_deref(), Some("Acer"));

        output.identity.make = None;
        output.identity.model = Some("Panel 123".into());
        assert_eq!(
            manufacturer_model_name(output).as_deref(),
            Some("Panel 123")
        );

        output.identity.model = None;
        assert_eq!(manufacturer_model_name(output), None);
    }
}
