//! Pure Rust declarative flexbox layout (`taffy`), hit-testing, and draw-list flattening.
//!
//! Completely free of Win32/GPU FFI so layout invariants and hit-testing run headlessly in unit tests.

use kanso_core::RgbaColor;
use taffy::prelude::*;

/// Logical pixel rectangle `(x, y, width, height)` relative to the overlay canvas origin.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    #[must_use]
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    #[must_use]
    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }

    #[must_use]
    pub fn intersect(self, other: Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.w).min(other.x + other.w);
        let y1 = (self.y + self.h).min(other.y + other.h);
        if x1 > x0 && y1 > y0 {
            Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
        } else {
            None
        }
    }
}

/// Logical pixel edge padding.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Insets {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Insets {
    #[must_use]
    pub const fn all(v: f32) -> Self {
        Self {
            left: v,
            top: v,
            right: v,
            bottom: v,
        }
    }

    #[must_use]
    pub const fn xy(x: f32, y: f32) -> Self {
        Self {
            left: x,
            top: y,
            right: x,
            bottom: y,
        }
    }
}

/// Flex layout axis.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Axis {
    #[default]
    Row,
    Column,
}

/// Cross-axis or main-axis alignment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    #[default]
    Start,
    Center,
    End,
    Stretch,
    SpaceBetween,
}

/// Text alignment inside a text box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextAlign {
    #[default]
    Leading,
    Center,
    Trailing,
}

/// Font family selector for DirectWrite text rendering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextFont {
    /// Standard Windows UI typeface (`Segoe UI Variable Text`).
    #[default]
    Ui,
    /// Native Windows system icon font (`Segoe Fluent Icons` on Win11, `Segoe MDL2 Assets` fallback).
    Icons,
}

/// Native Direct2D `ID2D1PathGeometry` vector primitive rendered at full resolution on any DPI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VectorShape {
    /// Concave top-left bezel shoulder fillet (`╭`) melting `MacBookNotch` into `y = 0`.
    NotchEarLeft,
    /// Concave top-right bezel shoulder fillet (`╮`) melting `MacBookNotch` into `y = 0`.
    NotchEarRight,
    /// Circular micro-progress ring (`fraction` in `0.0..=1.0`, `stroke_width` in pt).
    ArcRing { fraction: f32, stroke_width: f32 },
}

/// Typography parameters for DirectWrite rendering.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStyle {
    pub size_pt: f32,
    pub weight: u16,
    pub color: RgbaColor,
    pub align: TextAlign,
    pub tabular_nums: bool,
    pub font: TextFont,
}

impl TextStyle {
    #[must_use]
    pub const fn new(size_pt: f32, weight: u16, color: RgbaColor) -> Self {
        Self {
            size_pt,
            weight,
            color,
            align: TextAlign::Leading,
            tabular_nums: false,
            font: TextFont::Ui,
        }
    }

    #[must_use]
    pub const fn centered(mut self) -> Self {
        self.align = TextAlign::Center;
        self
    }

    #[must_use]
    pub const fn icon_font(mut self) -> Self {
        self.font = TextFont::Icons;
        self.align = TextAlign::Center;
        self
    }

    #[must_use]
    pub const fn tabular(mut self) -> Self {
        self.tabular_nums = true;
        self
    }
}

/// Optical parameters for a hardware-refracted Liquid / Frozen Glass island surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlassAppearance {
    /// Optical blur radius in logical points (`1.0..=20.0`).
    pub blur_sigma_pt: f32,
    /// Width of the curved glass edge bevel in logical points (`4.0..=18.0`).
    pub bevel_pt: f32,
    /// Snell edge refraction & lens bend strength (`0.0..=1.0`).
    pub refraction: f32,
    /// Chromatic RGB prism dispersion at curved edges (`0.0..=1.0`).
    pub dispersion: f32,
    /// Backdrop color saturation / vibrancy boost (`1.0..=1.8`).
    pub vibrancy: f32,
    /// Whether the active palette is a dark surface (guides optical clarity lift).
    pub is_dark: bool,
    /// Translucent tint wash composited over the refracted desktop backdrop.
    pub tint: RgbaColor,
    /// Directional Fresnel specular highlight & caustic color.
    pub specular_rim: RgbaColor,
    /// Crisp hairline border color.
    pub border: RgbaColor,
    /// Hairline border width in logical points.
    pub border_width: f32,
    /// Soft ambient drop shadow strength behind the glass pill (`0.0..=1.0`).
    pub shadow_alpha: f32,
}

/// Declarative UI tree node laid out by `taffy` and rendered by `kanso-ui`.
#[derive(Clone, Debug)]
pub struct UiNode {
    pub hit_id: Option<String>,
    pub interactive_surface: bool,
    pub axis: Axis,
    pub justify: Align,
    pub align_items: Align,
    pub gap: f32,
    pub padding: Insets,
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub min_width: Option<f32>,
    pub max_width: Option<f32>,
    pub grow: f32,
    pub scroll_y: Option<f32>,
    pub radius: f32,
    pub fill: Option<RgbaColor>,
    pub border: Option<(f32, RgbaColor)>,
    pub glass: Option<GlassAppearance>,
    pub text: Option<(String, TextStyle)>,
    pub icon_key: Option<(String, f32)>,
    pub fallback_letter: Option<(String, RgbaColor)>,
    pub vector_shape: Option<(VectorShape, RgbaColor)>,
    pub children: Vec<UiNode>,
}

impl Default for UiNode {
    fn default() -> Self {
        Self {
            hit_id: None,
            interactive_surface: false,
            axis: Axis::Row,
            justify: Align::Start,
            align_items: Align::Center,
            gap: 0.0,
            padding: Insets::default(),
            width: None,
            height: None,
            min_width: None,
            max_width: None,
            grow: 0.0,
            scroll_y: None,
            radius: 0.0,
            fill: None,
            border: None,
            glass: None,
            text: None,
            icon_key: None,
            fallback_letter: None,
            vector_shape: None,
            children: Vec::new(),
        }
    }
}

impl UiNode {
    #[must_use]
    pub fn row() -> Self {
        Self {
            axis: Axis::Row,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn col() -> Self {
        Self {
            axis: Axis::Column,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn spacer() -> Self {
        Self {
            grow: 1.0,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn label(text: impl Into<String>, style: TextStyle) -> Self {
        Self {
            text: Some((text.into(), style)),
            ..Self::default()
        }
    }

    /// Renders a native Windows system icon glyph (`Segoe Fluent Icons` / `Segoe MDL2 Assets`).
    #[must_use]
    pub fn fluent_icon(glyph: impl Into<String>, size_pt: f32, color: RgbaColor) -> Self {
        let box_sz = (size_pt + 2.0).ceil();
        Self {
            width: Some(box_sz),
            height: Some(box_sz),
            text: Some((
                glyph.into(),
                TextStyle::new(size_pt, 400, color).icon_font(),
            )),
            ..Self::default()
        }
    }

    /// Renders a Direct2D `ID2D1PathGeometry` vector shape (`NotchEar*`, `ArcRing`).
    #[must_use]
    pub fn vector_shape(shape: VectorShape, w: f32, h: f32, color: RgbaColor) -> Self {
        Self {
            width: Some(w),
            height: Some(h),
            vector_shape: Some((shape, color)),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn icon(icon_key: impl Into<String>, size_pt: f32) -> Self {
        Self {
            width: Some(size_pt),
            height: Some(size_pt),
            icon_key: Some((icon_key.into(), size_pt)),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_fallback_badge(mut self, letter: impl Into<String>, bg: RgbaColor) -> Self {
        self.fallback_letter = Some((letter.into(), bg));
        self
    }

    #[must_use]
    pub fn hit_id(mut self, id: impl Into<String>) -> Self {
        self.hit_id = Some(id.into());
        self.interactive_surface = true;
        self
    }

    #[must_use]
    pub fn interactive(mut self) -> Self {
        self.interactive_surface = true;
        self
    }

    #[must_use]
    pub fn justify(mut self, j: Align) -> Self {
        self.justify = j;
        self
    }

    #[must_use]
    pub fn align_items(mut self, a: Align) -> Self {
        self.align_items = a;
        self
    }

    #[must_use]
    pub fn gap(mut self, g: f32) -> Self {
        self.gap = g;
        self
    }

    #[must_use]
    pub fn pad(mut self, p: Insets) -> Self {
        self.padding = p;
        self
    }

    #[must_use]
    pub fn size(mut self, w: f32, h: f32) -> Self {
        self.width = Some(w);
        self.height = Some(h);
        self
    }

    #[must_use]
    pub fn w(mut self, w: f32) -> Self {
        self.width = Some(w);
        self
    }

    #[must_use]
    pub fn h(mut self, h: f32) -> Self {
        self.height = Some(h);
        self
    }

    #[must_use]
    pub fn min_w(mut self, w: f32) -> Self {
        self.min_width = Some(w);
        self
    }

    #[must_use]
    pub fn max_w(mut self, w: f32) -> Self {
        self.max_width = Some(w);
        self
    }

    #[must_use]
    pub fn grow(mut self, g: f32) -> Self {
        self.grow = g;
        self
    }

    #[must_use]
    pub fn radius(mut self, r: f32) -> Self {
        self.radius = r;
        self
    }

    #[must_use]
    pub fn fill(mut self, color: RgbaColor) -> Self {
        self.fill = Some(color);
        self
    }

    #[must_use]
    pub fn border(mut self, width: f32, color: RgbaColor) -> Self {
        self.border = Some((width, color));
        self
    }

    #[must_use]
    pub fn glass(mut self, g: GlassAppearance) -> Self {
        self.glass = Some(g);
        self.interactive_surface = true;
        self
    }

    /// Applies a [`GlassAppearance`] shader surface without marking the node as interactive
    /// (used for click-through overlays such as the resting top-bezel Notch indicator).
    #[must_use]
    pub fn glass_passive(mut self, g: GlassAppearance) -> Self {
        self.glass = Some(g);
        self
    }

    #[must_use]
    pub fn child(mut self, c: UiNode) -> Self {
        self.children.push(c);
        self
    }

    #[must_use]
    pub fn children(mut self, cs: impl IntoIterator<Item = UiNode>) -> Self {
        self.children.extend(cs);
        self
    }

    /// Marks this container as vertically scrollable with the given offset in logical points.
    #[must_use]
    pub fn scroll_y(mut self, offset: f32) -> Self {
        self.scroll_y = Some(if offset.is_finite() {
            offset.max(0.0)
        } else {
            0.0
        });
        self
    }
}

/// Interactive hit-test region produced by layout.
#[derive(Clone, Debug, PartialEq)]
pub struct HitRegion {
    pub id: String,
    pub rect: Rect,
}

/// Flattened, z-ordered primitive emitted by layout for Direct2D rendering.
#[derive(Clone, Debug, PartialEq)]
pub enum DrawCmd {
    GlassPill {
        rect: Rect,
        radius: f32,
        appearance: GlassAppearance,
    },
    FillRoundedRect {
        rect: Rect,
        radius: f32,
        color: RgbaColor,
    },
    StrokeRoundedRect {
        rect: Rect,
        radius: f32,
        width: f32,
        color: RgbaColor,
    },
    Icon {
        rect: Rect,
        icon_key: String,
        fallback_letter: Option<(String, RgbaColor)>,
        radius: f32,
    },
    Text {
        rect: Rect,
        text: String,
        style: TextStyle,
    },
    VectorShape {
        rect: Rect,
        shape: VectorShape,
        color: RgbaColor,
    },
    PushClip {
        rect: Rect,
    },
    PopClip,
}

/// Complete layout pass result: flattened draw list, clickable hit regions, and opaque island bounds.
#[derive(Clone, Debug, Default)]
pub struct LayoutResult {
    pub commands: Vec<DrawCmd>,
    pub hit_regions: Vec<HitRegion>,
    /// Regions that should capture pointer input (gaps outside these rects remain click-through).
    pub interactive_rects: Vec<Rect>,
    /// Maximum vertical scroll offset across all `scroll_y` containers in this layout.
    pub scroll_max_y: f32,
}

impl LayoutResult {
    /// Returns the topmost (last-painted) hit region containing `(x, y)` in logical points.
    #[must_use]
    pub fn hit_test(&self, x: f32, y: f32) -> Option<&HitRegion> {
        self.hit_regions
            .iter()
            .rev()
            .find(|r| r.rect.contains(x, y))
    }

    /// Returns `true` if `(x, y)` lies over any interactive island/surface (not transparent click-through space).
    #[must_use]
    pub fn is_interactive_point(&self, x: f32, y: f32) -> bool {
        self.interactive_rects.iter().any(|r| r.contains(x, y))
    }
}

/// Fallback pure-Rust text size heuristic used for headless layout tests.
#[must_use]
pub fn estimate_text_size(text: &str, style: TextStyle) -> (f32, f32) {
    let est_w = (text.chars().count() as f32 * style.size_pt * 0.62 + 2.0).max(8.0);
    let est_h = (style.size_pt * 1.35).ceil();
    (est_w, est_h)
}

/// Computes `taffy` flexbox layout for `root` inside `(width_pt, height_pt)` using a fallback
/// pure-Rust text estimator (ideal for headless unit tests).
#[must_use]
pub fn compute_layout(root: &UiNode, width_pt: f32, height_pt: f32) -> LayoutResult {
    compute_layout_with_measure(root, width_pt, height_pt, estimate_text_size)
}

/// Computes `taffy` flexbox layout for `root` inside `(width_pt, height_pt)` using an exact
/// platform text measurer (such as DirectWrite `IDWriteTextLayout::GetMetrics`).
#[must_use]
pub fn compute_layout_with_measure<F>(
    root: &UiNode,
    width_pt: f32,
    height_pt: f32,
    mut measure_text: F,
) -> LayoutResult
where
    F: FnMut(&str, TextStyle) -> (f32, f32),
{
    let mut tree: TaffyTree<usize> = TaffyTree::new();
    let mut flat_nodes: Vec<&UiNode> = Vec::new();

    fn insert_node<'a, F: FnMut(&str, TextStyle) -> (f32, f32)>(
        tree: &mut TaffyTree<usize>,
        flat: &mut Vec<&'a UiNode>,
        node: &'a UiNode,
        in_scroll: bool,
        measure_text: &mut F,
    ) -> NodeId {
        let child_in_scroll = node.scroll_y.is_some();
        let child_ids: Vec<NodeId> = node
            .children
            .iter()
            .map(|c| insert_node(tree, flat, c, child_in_scroll, measure_text))
            .collect();

        let idx = flat.len();
        flat.push(node);

        let (resolved_w, resolved_h) = if let Some((ref s, style)) = node.text {
            let (mw, mh) = measure_text(s, style);
            (node.width.or(Some(mw)), node.height.or(Some(mh)))
        } else {
            (node.width, node.height)
        };

        let style = Style {
            display: Display::Flex,
            flex_direction: match node.axis {
                Axis::Row => FlexDirection::Row,
                Axis::Column => FlexDirection::Column,
            },
            justify_content: match node.justify {
                Align::Start => JustifyContent::FLEX_START,
                Align::Center => JustifyContent::CENTER,
                Align::End => JustifyContent::FLEX_END,
                Align::Stretch => JustifyContent::STRETCH,
                Align::SpaceBetween => JustifyContent::SPACE_BETWEEN,
            },
            align_items: match node.align_items {
                Align::Start => AlignItems::FLEX_START,
                Align::Center => AlignItems::CENTER,
                Align::End => AlignItems::FLEX_END,
                Align::Stretch => AlignItems::STRETCH,
                Align::SpaceBetween => AlignItems::CENTER,
            },
            gap: Size {
                width: length(node.gap),
                height: length(node.gap),
            },
            padding: taffy::Rect {
                left: length(node.padding.left),
                right: length(node.padding.right),
                top: length(node.padding.top),
                bottom: length(node.padding.bottom),
            },
            size: Size {
                width: resolved_w.map(length).unwrap_or_else(auto),
                height: resolved_h.map(length).unwrap_or_else(auto),
            },
            min_size: Size {
                width: node.min_width.map(length).unwrap_or_else(auto),
                height: auto(),
            },
            max_size: Size {
                width: node.max_width.map(length).unwrap_or_else(auto),
                height: auto(),
            },
            flex_grow: node.grow,
            flex_shrink: if in_scroll { 0.0 } else { 1.0 },
            ..Style::DEFAULT
        };

        let id = tree
            .new_with_children(style, &child_ids)
            .expect("taffy node allocation");
        let _ = tree.set_node_context(id, Some(idx));
        id
    }

    let root_id = insert_node(&mut tree, &mut flat_nodes, root, false, &mut measure_text);
    let _ = tree.compute_layout(
        root_id,
        Size {
            width: AvailableSpace::Definite(width_pt.max(1.0)),
            height: AvailableSpace::Definite(height_pt.max(1.0)),
        },
    );

    let mut out = LayoutResult::default();

    fn emit(
        tree: &TaffyTree<usize>,
        flat: &[&UiNode],
        id: NodeId,
        origin_x: f32,
        origin_y: f32,
        clip: Option<Rect>,
        out: &mut LayoutResult,
    ) {
        let Ok(layout) = tree.layout(id) else {
            return;
        };
        let x = origin_x + layout.location.x;
        let y = origin_y + layout.location.y;
        let rect = Rect::new(x, y, layout.size.width, layout.size.height);

        let clipped_rect = match clip {
            Some(c) => rect.intersect(c),
            None => (rect.w > 0.0 && rect.h > 0.0).then_some(rect),
        };

        if let Some(&idx) = tree.get_node_context(id) {
            let node = flat[idx];
            if node.interactive_surface
                && let Some(cr) = clipped_rect
            {
                out.interactive_rects.push(cr);
            }
            if let Some(ref hit) = node.hit_id
                && let Some(cr) = clipped_rect
            {
                out.hit_regions.push(HitRegion {
                    id: hit.clone(),
                    rect: cr,
                });
            }
            if let Some(glass) = node.glass {
                out.commands.push(DrawCmd::GlassPill {
                    rect,
                    radius: node.radius,
                    appearance: glass,
                });
            }
            if let Some(fill) = node.fill
                && fill.a > 0
            {
                out.commands.push(DrawCmd::FillRoundedRect {
                    rect,
                    radius: node.radius,
                    color: fill,
                });
            }
            if let Some((bw, bcol)) = node.border
                && bw > 0.0
                && bcol.a > 0
            {
                out.commands.push(DrawCmd::StrokeRoundedRect {
                    rect,
                    radius: node.radius,
                    width: bw,
                    color: bcol,
                });
            }
            if let Some((ref key, _)) = node.icon_key {
                out.commands.push(DrawCmd::Icon {
                    rect,
                    icon_key: key.clone(),
                    fallback_letter: node.fallback_letter.clone(),
                    radius: node.radius,
                });
            }
            if let Some((ref text, style)) = node.text {
                out.commands.push(DrawCmd::Text {
                    rect,
                    text: text.clone(),
                    style,
                });
            }
            if let Some((shape, color)) = node.vector_shape
                && color.a > 0
            {
                out.commands
                    .push(DrawCmd::VectorShape { rect, shape, color });
            }

            if let Some(raw_scroll) = node.scroll_y {
                let mut content_bottom = 0.0f32;
                if let Ok(children) = tree.children(id) {
                    for &child in &children {
                        if let Ok(cl) = tree.layout(child) {
                            content_bottom = content_bottom.max(cl.location.y + cl.size.height);
                        }
                    }
                    let max_scroll = (content_bottom + node.padding.bottom - rect.h).max(0.0);
                    out.scroll_max_y = out.scroll_max_y.max(max_scroll);
                    let offset = raw_scroll.clamp(0.0, max_scroll);
                    let next_clip = match clip {
                        Some(c) => c.intersect(rect),
                        None => Some(rect),
                    };
                    out.commands.push(DrawCmd::PushClip { rect });
                    for child in children {
                        emit(tree, flat, child, x, y - offset, next_clip, out);
                    }
                    out.commands.push(DrawCmd::PopClip);
                    return;
                }
            }
        }

        if let Ok(children) = tree.children(id) {
            for child in children {
                emit(tree, flat, child, x, y, clip, out);
            }
        }
    }

    emit(&tree, &flat_nodes, root_id, 0.0, 0.0, None, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_islands_layout_leaves_gaps_click_through_and_hits_buttons() {
        let glass = GlassAppearance {
            blur_sigma_pt: 3.5,
            bevel_pt: 12.0,
            refraction: 0.45,
            dispersion: 0.22,
            vibrancy: 1.48,
            is_dark: true,
            tint: RgbaColor::new(16, 18, 26, 36),
            specular_rim: RgbaColor::new(255, 255, 255, 110),
            border: RgbaColor::new(255, 255, 255, 55),
            border_width: 0.75,
            shadow_alpha: 0.35,
        };

        let left = UiNode::row()
            .h(48.0)
            .pad(Insets::xy(10.0, 0.0))
            .radius(16.0)
            .glass(glass)
            .hit_id("island-left")
            .child(UiNode::row().size(32.0, 32.0).hit_id("btn-start"));

        let right = UiNode::row()
            .h(48.0)
            .pad(Insets::xy(10.0, 0.0))
            .radius(16.0)
            .glass(glass)
            .hit_id("island-right")
            .child(UiNode::label(
                "12:00",
                TextStyle::new(12.0, 600, RgbaColor::rgb(245, 248, 255)).tabular(),
            ));

        let root = UiNode::row()
            .size(1200.0, 56.0)
            .justify(Align::SpaceBetween)
            .align_items(Align::Center)
            .pad(Insets::xy(10.0, 0.0))
            .child(left)
            .child(right);

        let res = compute_layout(&root, 1200.0, 56.0);

        // Center gap between left & right islands must be click-through!
        assert!(!res.is_interactive_point(600.0, 28.0));
        assert!(res.is_interactive_point(30.0, 28.0));
        assert!(res.is_interactive_point(1165.0, 28.0));

        // Topmost hit on the Start button should resolve to btn-start, not island-left.
        let hit = res.hit_test(30.0, 28.0).expect("btn-start hit");
        assert_eq!(hit.id, "btn-start");
    }

    #[test]
    fn compute_layout_with_measure_uses_custom_text_metrics() {
        let root = UiNode::row().size(400.0, 40.0).child(UiNode::label(
            "Wide Localized Text",
            TextStyle::new(12.0, 700, RgbaColor::rgb(255, 255, 255)),
        ));
        let res = compute_layout_with_measure(&root, 400.0, 40.0, |_, _| (188.0, 20.0));
        let text_rect = res
            .commands
            .iter()
            .find_map(|c| match c {
                DrawCmd::Text { rect, .. } => Some(*rect),
                _ => None,
            })
            .expect("text draw command");
        assert!((text_rect.w - 188.0).abs() < 0.01);
        assert!((text_rect.h - 20.0).abs() < 0.01);
    }

    #[test]
    fn scroll_y_clips_hit_regions_shifts_children_and_emits_balanced_clip_cmds() {
        let mut viewport = UiNode::col().size(300.0, 120.0).scroll_y(100.0);
        for i in 0..5 {
            viewport = viewport.child(UiNode::row().size(280.0, 60.0).hit_id(format!("row-{i}")));
        }
        let res = compute_layout(&viewport, 300.0, 120.0);
        assert!((res.scroll_max_y - 180.0).abs() < 0.01);

        let push_count = res
            .commands
            .iter()
            .filter(|c| matches!(c, DrawCmd::PushClip { .. }))
            .count();
        let pop_count = res
            .commands
            .iter()
            .filter(|c| matches!(c, DrawCmd::PopClip))
            .count();
        assert_eq!(push_count, 1);
        assert_eq!(pop_count, 1);

        // row-0 (0..60) is scrolled completely above viewport when scroll_y = 100.
        assert!(res.hit_regions.iter().all(|h| h.id != "row-0"));
        // row-2 (120..180 shifted to 20..80) is fully visible.
        let r2 = res
            .hit_regions
            .iter()
            .find(|h| h.id == "row-2")
            .expect("row-2 visible");
        assert!((r2.rect.y - 20.0).abs() < 0.01);
        // row-4 (240..300 shifted to 140..200) is below the 120pt viewport.
        assert!(res.hit_regions.iter().all(|h| h.id != "row-4"));
    }
}
