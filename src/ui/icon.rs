use std::borrow::Cow;
use std::path::Path;
use std::time::Duration;

use gpui::{
    App, AssetSource, Pixels, SharedString, Transformation, Window, percentage, prelude::*, svg,
};

use super::animation::phase;
use super::theme::Color;
use crate::settings::Settings;

const SPINNER_PERIOD: Duration = Duration::from_millis(900);

macro_rules! icons {
    ($($variant:ident => $file:literal),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum IconName { $($variant),* }

        impl IconName {
            pub fn path(self) -> &'static str {
                match self { $(IconName::$variant => concat!("icons/", $file, ".svg")),* }
            }
        }

        /// Icons are compiled into the binary; there is nothing to install next to it.
        pub struct Assets;

        impl AssetSource for Assets {
            fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
                Ok(match path {
                    $(concat!("icons/", $file, ".svg") => Some(Cow::Borrowed(
                        include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icons/", $file, ".svg")).as_slice(),
                    )),)*
                    _ => None,
                })
            }

            fn list(&self, _path: &str) -> gpui::Result<Vec<SharedString>> {
                Ok(vec![$(SharedString::from(concat!("icons/", $file, ".svg"))),*])
            }
        }
    };
}

icons! {
    ArrowDown => "arrow_down",
    ArrowUp => "arrow_up",
    Archive => "archive",
    Check => "check",
    ChevronDown => "chevron_down",
    ChevronRight => "chevron_right",
    Close => "close",
    CloseAll => "close_all",
    Compact => "compact",
    Copy => "copy",
    Dash => "dash",
    Diff => "diff",
    Ellipsis => "ellipsis",
    Eye => "eye",
    EyeOff => "eye_off",
    File => "file",
    Folder => "folder",
    Fork => "fork",
    Rewind => "rewind",
    FolderOpen => "folder_open",
    Image => "image",
    Info => "info",
    LoadCircle => "load_circle",
    Maximize => "maximize",
    ListTree => "list_tree",
    Message => "message",
    Microphone => "microphone",
    PanelLeft => "panel_left",
    PanelRight => "panel_right",
    Pencil => "pencil",
    Plus => "plus",
    Quote => "quote",
    Refresh => "refresh",
    Restore => "restore",
    Search => "search",
    Server => "server",
    Settings => "settings",
    Slash => "slash",
    Sparkle => "sparkle",
    Stop => "stop",
    Terminal => "terminal",
    Tool => "tool",
    Trash => "trash",
    Warning => "warning",
}

/// Icon and color for a file or folder in the files panel and tabs.
pub fn file_icon(path: &Path, is_dir: bool, expanded: bool) -> (IconName, Color) {
    if is_dir {
        return (
            if expanded {
                IconName::FolderOpen
            } else {
                IconName::Folder
            },
            Color::Muted,
        );
    }
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" => {
            (IconName::Image, Color::Accent)
        }
        "sh" | "bash" | "zsh" | "fish" | "ps1" => (IconName::Terminal, Color::Success),
        "diff" | "patch" => (IconName::Diff, Color::Warning),
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "c" | "h" | "cc"
        | "cpp" | "hpp" | "java" | "kt" | "kts" | "rb" | "php" | "lua" | "zig" | "swift" | "cs"
        | "vue" | "svelte" | "html" | "css" | "scss" => (IconName::File, Color::Accent),
        "md" | "markdown" | "txt" | "rst" => (IconName::File, Color::Warning),
        "json" | "toml" | "yaml" | "yml" | "ini" | "conf" | "cfg" | "lock" => {
            (IconName::File, Color::Muted)
        }
        _ => (IconName::File, Color::Muted),
    }
}

impl IconName {
    /// Names plugins may use in their manifests (see docs/PLUGINS.md).
    pub fn from_plugin_name(name: &str) -> Option<Self> {
        Some(match name {
            "microphone" => IconName::Microphone,
            "terminal" => IconName::Terminal,
            "file" => IconName::File,
            "sparkle" => IconName::Sparkle,
            "message" => IconName::Message,
            "tool" => IconName::Tool,
            "folder" => IconName::Folder,
            "refresh" => IconName::Refresh,
            "check" => IconName::Check,
            "info" => IconName::Info,
            "warning" => IconName::Warning,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IconSize {
    XSmall,
    #[default]
    Small,
    Medium,
    Large,
}

impl IconSize {
    /// Width and height at scale 1.
    fn base(self) -> f32 {
        match self {
            IconSize::XSmall => 12.,
            IconSize::Small => 14.,
            IconSize::Medium => 16.,
            IconSize::Large => 24.,
        }
    }

    /// Width and height in pixels. Icons sit next to interface text, so they
    /// follow `ui_font_scale` with it.
    pub(crate) fn pixels(self, settings: &Settings) -> Pixels {
        settings.ui_px(self.base())
    }
}

#[derive(IntoElement)]
pub struct Icon {
    name: IconName,
    size: IconSize,
    color: Color,
}

impl Icon {
    pub fn new(name: IconName) -> Self {
        Self {
            name,
            size: IconSize::default(),
            color: Color::default(),
        }
    }

    pub fn size(mut self, size: IconSize) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }
}

impl RenderOnce for Icon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        svg()
            .path(self.name.path())
            .flex_none()
            .size(self.size.pixels(Settings::get(cx)))
            .text_color(self.color.icon(cx))
    }
}

/// A rotating loader. Its angle comes from wall time, so the owning view only
/// needs an active [`super::AnimationTicker`] to keep it turning.
#[derive(IntoElement)]
pub struct Spinner {
    size: IconSize,
    color: Color,
}

impl Spinner {
    pub fn new() -> Self {
        Self {
            size: IconSize::Small,
            color: Color::Muted,
        }
    }

    pub fn size(mut self, size: IconSize) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }
}

impl RenderOnce for Spinner {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        svg()
            .path(IconName::LoadCircle.path())
            .flex_none()
            .size(self.size.pixels(Settings::get(cx)))
            .text_color(self.color.icon(cx))
            .with_transformation(Transformation::rotate(percentage(phase(SPINNER_PERIOD))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_icons_follow_extensions() {
        assert_eq!(
            file_icon(Path::new("a.rs"), false, false),
            (IconName::File, Color::Accent)
        );
        assert_eq!(
            file_icon(Path::new("photo.PNG"), false, false),
            (IconName::Image, Color::Accent)
        );
        assert_eq!(
            file_icon(Path::new("run.sh"), false, false),
            (IconName::Terminal, Color::Success)
        );
        assert_eq!(
            file_icon(Path::new("src"), true, false),
            (IconName::Folder, Color::Muted)
        );
        assert_eq!(
            file_icon(Path::new("src"), true, true),
            (IconName::FolderOpen, Color::Muted)
        );
        assert_eq!(
            file_icon(Path::new("notes.unknown"), false, false),
            (IconName::File, Color::Muted)
        );
    }
}
