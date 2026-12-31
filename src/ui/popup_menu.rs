//! A popup menu over a right-click, like Zed's context menus: a bordered
//! panel of rows floating above the view that opened it.

use gpui::{
    App, ClickEvent, Corner, ElementId, MouseButton, MouseDownEvent, Pixels, Point, SharedString,
    Window, anchored, deferred, div, prelude::*, px,
};

use super::icon::{Icon, IconName, IconSize};
use super::label::{Label, LabelSize};
use super::list_item::KeyHint;
use super::scale::ui_px;
use super::theme::{ActiveTheme as _, Color};
use super::{h_flex, v_flex};

const ROW_HEIGHT: f32 = 28.;
/// A longer label (a setup has a name of the user's) is cut off.
const MAX_WIDTH: f32 = 360.;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
type DismissHandler = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;

enum Leading {
    None,
    Icon(IconName),
    Check(bool),
}

/// One row of a [`PopupMenu`]. Without `icon` or `check` nothing is kept free
/// for them: the label starts at the left edge.
pub struct PopupMenuRow {
    id: ElementId,
    leading: Leading,
    label: SharedString,
    shortcut: Option<SharedString>,
    color: Color,
    enabled: bool,
    on_click: ClickHandler,
}

impl PopupMenuRow {
    pub fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            leading: Leading::None,
            label: label.into(),
            shortcut: None,
            color: Color::Default,
            enabled: true,
            on_click: Box::new(on_click),
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.leading = Leading::Icon(icon);
        self
    }

    /// A check column as wide as the icon slot, so labels of checked and
    /// unchecked rows line up.
    pub fn check(mut self, checked: bool) -> Self {
        self.leading = Leading::Check(checked);
        self
    }

    /// Keys shown at the right end of the row.
    pub fn shortcut(mut self, keys: impl Into<SharedString>) -> Self {
        self.shortcut = Some(keys.into());
        self
    }

    /// Icon and label take `color`, e.g. a destructive action.
    pub fn color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }

    /// A disabled row is dimmed and takes no clicks.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

enum Entry {
    Item(PopupMenuRow),
    Section(SharedString),
    Separator,
}

/// A menu shown at `position` (window coordinates) over everything else. The
/// owner keeps whether it is open and closes it in [`PopupMenu::on_dismiss`].
#[derive(IntoElement)]
pub struct PopupMenu {
    id: ElementId,
    position: Point<Pixels>,
    anchor: Option<Corner>,
    width: Option<Pixels>,
    entries: Vec<Entry>,
    on_dismiss: Option<DismissHandler>,
}

impl PopupMenu {
    pub fn new(id: impl Into<ElementId>, position: Point<Pixels>) -> Self {
        Self {
            id: id.into(),
            position,
            anchor: None,
            width: None,
            entries: Vec::new(),
            on_dismiss: None,
        }
    }

    /// Corner of the menu that sits at `position`; the top-left one without it.
    pub fn anchor(mut self, corner: Corner) -> Self {
        self.anchor = Some(corner);
        self
    }

    /// The least width of the panel. It grows with its longest label, which
    /// differs a lot between languages.
    pub fn width(mut self, width: Pixels) -> Self {
        self.width = Some(width);
        self
    }

    /// Called when a press lands outside the menu.
    pub fn on_dismiss(
        mut self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_dismiss = Some(Box::new(handler));
        self
    }

    /// One row of the panel; `on_click` can close the menu through its owner.
    pub fn item(
        self,
        id: impl Into<ElementId>,
        icon: IconName,
        label: impl Into<SharedString>,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.row(PopupMenuRow::new(id, label, on_click).icon(icon))
    }

    /// A row whose icon and label take `color`, e.g. a destructive action.
    pub fn item_colored(
        self,
        id: impl Into<ElementId>,
        icon: IconName,
        label: impl Into<SharedString>,
        color: Color,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.row(
            PopupMenuRow::new(id, label, on_click)
                .icon(icon)
                .color(color),
        )
    }

    pub fn row(mut self, row: PopupMenuRow) -> Self {
        self.entries.push(Entry::Item(row));
        self
    }

    pub fn rows(mut self, rows: impl IntoIterator<Item = PopupMenuRow>) -> Self {
        self.entries.extend(rows.into_iter().map(Entry::Item));
        self
    }

    /// A small heading over the rows under it, not clickable.
    pub fn section(mut self, text: impl Into<SharedString>) -> Self {
        self.entries.push(Entry::Section(text.into()));
        self
    }

    pub fn separator(mut self) -> Self {
        self.entries.push(Entry::Separator);
        self
    }
}

impl RenderOnce for PopupMenu {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.theme().colors.clone();
        deferred(
            anchored()
                .position(self.position)
                .anchor(self.anchor.unwrap_or(Corner::TopLeft))
                .child(
                    v_flex()
                        .id(self.id)
                        .when_some(self.width, |this, width| this.min_w(width))
                        .max_w(ui_px(MAX_WIDTH, cx))
                        .p(px(4.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.elevated_surface_background)
                        .shadow_lg()
                        .occlude()
                        // A press on the menu must not reach what is under it.
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .when_some(self.on_dismiss, |this, on_dismiss| {
                            this.on_mouse_down_out(move |event, window, cx| {
                                on_dismiss(event, window, cx)
                            })
                        })
                        .children(self.entries.into_iter().map(|entry| {
                            match entry {
                                Entry::Separator => div()
                                    .my(px(4.))
                                    .h(px(1.))
                                    .bg(colors.border_variant)
                                    .into_any_element(),
                                Entry::Section(text) => div()
                                    .px(px(8.))
                                    .py(px(4.))
                                    .child(
                                        Label::new(text)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Placeholder),
                                    )
                                    .into_any_element(),
                                Entry::Item(PopupMenuRow {
                                    id,
                                    leading,
                                    label,
                                    shortcut,
                                    color,
                                    enabled,
                                    on_click,
                                }) => {
                                    let label = Label::new(label)
                                        .size(LabelSize::Small)
                                        .color(color)
                                        .truncate();
                                    let row = h_flex()
                                        .id(id)
                                        .h(ui_px(ROW_HEIGHT, cx))
                                        .px(px(8.))
                                        .gap(px(8.))
                                        .rounded(px(5.))
                                        .when(enabled, |this| {
                                            this.cursor_pointer()
                                                .hover(|style| style.bg(colors.element_hover))
                                        })
                                        .when(!enabled, |this| this.opacity(0.45));
                                    let row = match leading {
                                        Leading::None => row,
                                        Leading::Icon(icon) => row.child(
                                            Icon::new(icon).size(IconSize::XSmall).color(color),
                                        ),
                                        Leading::Check(checked) => {
                                            row.child(div().flex_none().w(ui_px(12., cx)).when(
                                                checked,
                                                |this| {
                                                    this.child(
                                                        Icon::new(IconName::Check)
                                                            .size(IconSize::XSmall),
                                                    )
                                                },
                                            ))
                                        }
                                    };
                                    row.child(div().flex_auto().min_w(px(0.)).child(label))
                                        .children(shortcut.map(KeyHint::new))
                                        .when(enabled, |this| this.on_click(on_click))
                                        .into_any_element()
                                }
                            }
                        })),
                ),
        )
        .with_priority(1)
    }
}
