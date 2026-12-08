//! ヘッダナビゲーション用の埋め込み SVG アイコン資産。
//!
//! GPUI の `svg()` 要素は単色アルファマスクとして描画されるため、
//! 2 色（`#8AB4F8` / `#F9AB00`）のナビゲーションアイコンは `AssetSource` 経由で
//! `img(ImageSource::Resource(Resource::Embedded(...)))` としてフルカラー描画する。

use std::borrow::Cow;

use gpui::{AssetSource, ImageSource, Resource, Result, SharedString};

pub const PLAYER: &str = "icons/player.svg";
pub const PLAYER_FILLED: &str = "icons/player-filled.svg";
pub const FEED: &str = "icons/feed.svg";
pub const FEED_FILLED: &str = "icons/feed-filled.svg";
pub const SEARCH: &str = "icons/search.svg";
pub const SEARCH_FILLED: &str = "icons/search-filled.svg";
pub const LIBRARY: &str = "icons/library.svg";
pub const LIBRARY_FILLED: &str = "icons/library-filled.svg";
pub const SETTINGS: &str = "icons/settings.svg";
pub const SETTINGS_FILLED: &str = "icons/settings-filled.svg";
pub const QUEUE: &str = "icons/queue.svg";
pub const QUEUE_FILLED: &str = "icons/queue-filled.svg";

const ALL_PATHS: &[&str] = &[
    PLAYER,
    PLAYER_FILLED,
    FEED,
    FEED_FILLED,
    SEARCH,
    SEARCH_FILLED,
    LIBRARY,
    LIBRARY_FILLED,
    SETTINGS,
    SETTINGS_FILLED,
    QUEUE,
    QUEUE_FILLED,
];

/// バイナリ内へ静的埋め込みしたナビゲーションアイコンを提供する `AssetSource`。
pub struct NavIconAssets;

impl AssetSource for NavIconAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let bytes: Option<&'static [u8]> = match path {
            PLAYER => Some(include_bytes!("../assets/icons/player.svg")),
            PLAYER_FILLED => Some(include_bytes!("../assets/icons/player-filled.svg")),
            FEED => Some(include_bytes!("../assets/icons/feed.svg")),
            FEED_FILLED => Some(include_bytes!("../assets/icons/feed-filled.svg")),
            SEARCH => Some(include_bytes!("../assets/icons/search.svg")),
            SEARCH_FILLED => Some(include_bytes!("../assets/icons/search-filled.svg")),
            LIBRARY => Some(include_bytes!("../assets/icons/library.svg")),
            LIBRARY_FILLED => Some(include_bytes!("../assets/icons/library-filled.svg")),
            SETTINGS => Some(include_bytes!("../assets/icons/settings.svg")),
            SETTINGS_FILLED => Some(include_bytes!("../assets/icons/settings-filled.svg")),
            QUEUE => Some(include_bytes!("../assets/icons/queue.svg")),
            QUEUE_FILLED => Some(include_bytes!("../assets/icons/queue-filled.svg")),
            _ => None,
        };
        Ok(bytes.map(Cow::Borrowed))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let prefix = if path.is_empty() || path.ends_with('/') {
            path.to_string()
        } else {
            format!("{path}/")
        };
        Ok(ALL_PATHS
            .iter()
            .filter(|p| p.starts_with(&prefix))
            .map(|p| SharedString::new_static(p))
            .collect())
    }
}

/// 埋め込み SVG パスを `ImageSource::Resource(Resource::Embedded(...))` へ明示変換する。
pub fn nav_icon_source(path: &'static str) -> ImageSource {
    ImageSource::Resource(Resource::Embedded(SharedString::new_static(path)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_nav_icons_are_embedded_and_valid_svg() {
        let assets = NavIconAssets;
        for &path in ALL_PATHS {
            let loaded = assets
                .load(path)
                .expect("load should not fail")
                .expect("icon asset must exist");
            let text = std::str::from_utf8(&loaded).expect("svg must be utf-8");
            assert!(
                text.trim_start().starts_with("<svg"),
                "{path} must start with <svg"
            );
        }
        assert!(assets.load("icons/nonexistent.svg").unwrap().is_none());
        assert_eq!(assets.list("icons").unwrap().len(), ALL_PATHS.len());
    }
}
