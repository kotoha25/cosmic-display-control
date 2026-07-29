// SPDX-License-Identifier: MPL-2.0

use cosmic::iced::Size;
use cosmic_display_control::app::{DisplayApp, Flags, parse_backend_mode};

const INITIAL_WINDOW_WIDTH: u16 = 720;
const INITIAL_WINDOW_HEIGHT: u16 = 760;

fn main() -> cosmic::iced::Result {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "cosmic_display_control=info".into()),
        )
        .init();
    let languages = i18n_embed::DesktopLanguageRequester::requested_languages();
    cosmic_display_control::i18n::init(&languages);
    let backend = parse_backend_mode(std::env::args().skip(1)).unwrap_or_else(|error| {
        tracing::warn!(%error, "invalid command line; using Wayland backend");
        cosmic_display_control::app::BackendMode::Wayland
    });
    cosmic::app::run::<DisplayApp>(
        cosmic::app::Settings::default().size(Size::new(
            f32::from(INITIAL_WINDOW_WIDTH),
            f32::from(INITIAL_WINDOW_HEIGHT),
        )),
        Flags { backend },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_window_uses_the_compact_initial_size() {
        assert_eq!(INITIAL_WINDOW_WIDTH, 720);
        assert_eq!(INITIAL_WINDOW_HEIGHT, 760);
    }
}
