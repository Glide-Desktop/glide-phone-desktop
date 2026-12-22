use std::collections::HashMap;
use std::hash::{BuildHasher, Hash};
use std::sync::{Mutex, OnceLock, PoisonError};

use super::icon::{ICON_SIDE, is_silhouette_bgra};

pub(super) fn app_icon_candidates(app_name: &str) -> Vec<String> {
    let lower = app_name.trim().to_lowercase();
    let mut out = Vec::new();
    let mapped: &[&str] = match lower.as_str() {
        "telegram" | "telegram x" | "nekogram" | "plus messenger" | "ayugram" | "forkgram" => {
            &["org.telegram.desktop", "telegram", "telegram-desktop", "io.github.tdesktop_x64.TDesktop"]
        }
        "whatsapp" | "whatsapp business" => {
            &["whatsapp", "com.whatsapp", "whatsapp-desktop", "io.github.mimbrero.WhatsAppDesktop", "com.rtosta.zapzap"]
        }
        "signal" => &["org.signal.Signal", "signal-desktop", "signal"],
        "viber" => &["com.viber.Viber", "viber"],
        "discord" => &["com.discordapp.Discord", "discord", "dev.vencord.Vesktop", "vesktop"],
        "instagram" => &["instagram", "com.instagram.Instagram"],
        "youtube" | "youtube revanced" | "revanced" => &["youtube", "com.google.android.youtube", "freetube"],
        "gmail" => &["gmail", "org.gnome.Geary", "thunderbird", "org.mozilla.Thunderbird", "mail-client"],
        "messages" | "google messages" | "повідомлення" | "sms" => {
            &["messages", "org.gnome.Polari", "internet-chat", "chat"]
        }
        "slack" => &["com.slack.Slack", "slack"],
        "spotify" | "youtube music" => &["com.spotify.Client", "spotify"],
        "chrome" | "google chrome" => &["google-chrome", "chromium", "com.google.Chrome"],
        "firefox" => &["firefox", "org.mozilla.firefox"],
        "github" => &["github-desktop", "github"],
        "facebook" | "messenger" => &["facebook", "messenger", "caprine"],
        "phone" | "телефон" | "дзвінки" => &["glide-phone", "phone"],
        _ => &[],
    };
    for &item in mapped {
        out.push(item.to_string());
    }
    if !app_name.trim().is_empty() && names_an_icon(&lower) {
        out.push(app_name.trim().to_string());
        out.push(lower.replace(' ', "-"));
        out.push(lower);
    }
    out
}

fn names_an_icon(name: &str) -> bool {
    !name.contains('/') && !name.starts_with('.')
}

fn preferred_icon_themes() -> &'static [String] {
    static THEMES: OnceLock<Vec<String>> = OnceLock::new();
    THEMES.get_or_init(|| {
        fn push_unique(themes: &mut Vec<String>, name: &str) {
            let trimmed = name.trim().trim_matches('"').trim_matches('\'');
            if !trimmed.is_empty() && !themes.iter().any(|existing| existing == trimmed) {
                themes.push(trimmed.to_string());
            }
        }

        let mut themes = Vec::new();
        if let Some(theme) = glide_sdk::look::Look::load().icon_theme {
            push_unique(&mut themes, &theme);
        }
        if let Some(config) = glide_config::config_home() {
            for dir in ["gtk-3.0", "gtk-4.0"] {
                if let Ok(ini) = std::fs::read_to_string(config.join(dir).join("settings.ini")) {
                    for line in ini.lines() {
                        if let Some((key, val)) = line.split_once('=')
                            && key.trim() == "gtk-icon-theme-name"
                        {
                            push_unique(&mut themes, val);
                        }
                    }
                }
            }
        }

        let roots = glide_desktop::icon::icon_roots();
        let resolved = glide_theme::icons::resolve(
            themes.first().map(String::as_str),
            glide_theme::Appearance::Dark,
            glide_theme::Accent::Blue,
            &roots,
        );
        push_unique(&mut themes, &resolved);
        for candidate in [
            "Glide-Colloid-Dark",
            "Colloid-Dark",
            "Colloid",
            "Papirus-Dark",
            "Papirus",
            "Tela",
            "WhiteSur",
            "MoreWaita",
            "breeze-dark",
            "breeze",
            "Adwaita",
            "hicolor",
        ] {
            push_unique(&mut themes, candidate);
        }
        themes
    })
}

const MAX_REMEMBERED_APP_ICONS: usize = 128;

pub(super) fn remembered<K: Eq + Hash + Clone, V: Clone, S: BuildHasher>(
    cache: &Mutex<HashMap<K, V, S>>, key: &K, limit: usize, find: impl FnOnce() -> V,
) -> V {
    if let Some(known) = cache.lock().unwrap_or_else(PoisonError::into_inner).get(key) {
        return known.clone();
    }
    let found = find();
    let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.len() >= limit {
        cache.clear();
    }
    cache.insert(key.clone(), found.clone());
    found
}

pub(super) fn load_themed_app_icon(app_name: &str) -> Option<Vec<u8>> {
    static ICONS: OnceLock<Mutex<HashMap<String, Option<Vec<u8>>>>> = OnceLock::new();
    let key = app_name.trim().to_lowercase();
    remembered(ICONS.get_or_init(Mutex::default), &key, MAX_REMEMBERED_APP_ICONS, || find_themed_app_icon(app_name))
}

fn find_themed_app_icon(app_name: &str) -> Option<Vec<u8>> {
    let mut candidates = app_icon_candidates(app_name);
    let lower = app_name.trim().to_lowercase();
    for app in glide_desktop::icon::list_applications() {
        if (app.name.to_lowercase() == lower || app.id.to_lowercase() == lower)
            && !app.icon.is_empty()
            && !candidates.contains(&app.icon)
        {
            candidates.insert(0, app.icon);
        }
    }

    for theme in preferred_icon_themes() {
        let mut loader = glide_desktop::icon::IconLoader::new(Some(theme.clone()));
        for candidate in &candidates {
            if let Some(bytes) = loader.load_named(candidate, ICON_SIDE)
                && !is_silhouette_bgra(bytes)
            {
                return Some(bytes.to_vec());
            }
            if let Some(bytes) = loader.load(candidate, ICON_SIDE)
                && !is_silhouette_bgra(bytes)
            {
                return Some(bytes.to_vec());
            }
        }
    }
    None
}
