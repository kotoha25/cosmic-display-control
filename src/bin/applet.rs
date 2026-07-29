// SPDX-License-Identifier: MPL-2.0

fn main() -> cosmic::iced::Result {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "cosmic_display_control=info".into()),
        )
        .init();
    let languages = i18n_embed::DesktopLanguageRequester::requested_languages();
    cosmic_display_control::i18n::init(&languages);
    cosmic::applet::run::<cosmic_display_control::applet::Applet>(())
}
