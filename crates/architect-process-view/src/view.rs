//! The view's input and theme as the wire carries them.
//!
//! On architect `main` these are `architect-workspace`'s (`Button`,
//! `ThemeTokens`, `ViewInput`); lean has no workspace, so they are
//! defined here with the same variants and fields, and the wire encodes
//! them byte for byte as main does.

use std::collections::BTreeMap;

/// The app's theme as tokens: CSS custom properties by name, without the
/// leading `--` (`"accent"` → `"#4f7cff"`). A kind that does not draw in
/// a DOM (a GPU scene) reads the colours it needs from here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThemeTokens(pub BTreeMap<String, String>);

impl ThemeTokens {
    #[must_use]
    pub fn with(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.0.insert(name.into(), value.into());
        self
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }
}

/// A pointer button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Primary,
    Secondary,
    Middle,
}

/// One input event, in the view's own logical coordinates.
#[derive(Debug, Clone, PartialEq)]
pub enum ViewInput {
    /// A button pressed at `x, y`. `mods` are the modifiers held as it
    /// was (`"Mod"`, `"Shift"`, `"Alt"`, `"Ctrl"`, as [`Key`](Self::Key)
    /// gives them).
    PointerDown {
        x: f32,
        y: f32,
        button: Button,
        mods: Vec<&'static str>,
    },
    /// The pointer moved to `x, y`, with `mods` held (a drag that adds).
    PointerMove {
        x: f32,
        y: f32,
        mods: Vec<&'static str>,
    },
    /// A button let go at `x, y`, with `mods` held.
    PointerUp {
        x: f32,
        y: f32,
        button: Button,
        mods: Vec<&'static str>,
    },
    /// Scrolled by `dx, dy` logical pixels, signed as the web's: a
    /// positive `dy` scrolls down. `x, y` are the pointer's position in
    /// the view's logical pixels; `mods` the held modifier names.
    Wheel {
        dx: f32,
        dy: f32,
        x: f32,
        y: f32,
        mods: Vec<&'static str>,
    },
    /// A finger, by its id: `phase` is `"start"`, `"move"`, `"end"` or
    /// `"cancel"`.
    Touch {
        id: u64,
        x: f32,
        y: f32,
        phase: &'static str,
    },
    /// A key by its `KeyboardEvent.key` name, with the held modifiers
    /// (`"Mod"`, `"Shift"`, `"Alt"`, `"Ctrl"`).
    Key {
        key: String,
        down: bool,
        modifiers: Vec<&'static str>,
    },
    /// Composed text: `preedit` while composing, then `commit`.
    Ime {
        preedit: String,
        commit: Option<String>,
    },
    /// The view got (`true`) or lost the keyboard focus.
    Focus(bool),
    /// The pointer left the view: its hover ends.
    PointerLeave,
}
