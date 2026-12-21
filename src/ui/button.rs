use std::marker::PhantomData;

use instant::Duration;

use crate::{
    context::{Context, MouseButtonState},
    flow::{GraphicsFlow, Out},
    render::Render,
    ui::{
        HAlign, Placement, VAlign, container::merge_outs, image::Icon, layout::Layout,
        text_label::TextLabel,
    },
};

#[derive(Default, PartialEq)]
enum VisualState {
    #[default]
    Normal,
    Hovered,
    Pressed,
}

/// Button content: text, an icon, or an icon with a caption below it.
pub enum ButtonContent {
    Text(TextLabel),
    Icon(Icon),
    IconText(Icon, TextLabel),
}

/// Share of the button height the caption of [`ButtonContent::IconText`] takes.
const CAPTION_SHARE: f32 = 0.3;

/// A clickable button with text or icon content.
///
/// Click detection is coordinate-based: the button tracks mouse state transitions
/// in `on_update` and fires when the mouse is released while hovering over the button.
///
/// # Example
///
/// ```ignore
/// use flow_ngin::ui::button::Button;
///
/// let btn = Button::<State, Event>::new()
///     .width(120)
///     .height(40)
///     .fill(normal_icon)
///     .hover_fill(hover_icon)
///     .click_fill(pressed_icon)
///     .with_text(TextLabel::new("Click me"))
///     .on_click(|| Event::ButtonPressed);
/// ```
pub struct Button<S, E: Send> {
    placement: Placement,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    content: Option<ButtonContent>,
    fill: Option<Icon>,
    hover: Option<Icon>,
    pressed: Option<Icon>,
    on_click_fn: Option<Box<dyn Fn(&Context, &S) -> E + 'static>>,
    on_click_fn_out: Option<Box<dyn Fn(&Context, &S) -> Out<S, E> + 'static>>,
    content_scale: f32,
    visual_state: VisualState,
    was_pressed: bool,
    _marker: PhantomData<S>,
}

impl<S: 'static, E: Send + 'static> Button<S, E> {
    pub fn init(&mut self, ctx: &Context) {
        let (x, y, w, h) = self
            .placement
            .resolve(0, 0, ctx.config.width, ctx.config.height);
        self.x = x;
        self.y = y;
        self.width = w;
        self.height = h;

        // Init content GPU resources.
        match &mut self.content {
            Some(ButtonContent::Text(label)) | Some(ButtonContent::IconText(_, label)) => {
                label.init(ctx)
            }
            Some(ButtonContent::Icon(_)) | None => {}
        }

        self.layout_content(&ctx.queue);
    }

    /// Create a button that fills its parent by default.
    ///
    /// Use `.width()`/`.height()` for explicit sizes, `.halign()`/`.valign()` for alignment.
    pub fn new() -> Self {
        Self {
            placement: Placement::default(),
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            content: None,
            fill: None,
            hover: None,
            pressed: None,
            on_click_fn: None,
            on_click_fn_out: None,
            content_scale: 0.8,
            visual_state: VisualState::Normal,
            was_pressed: false,
            _marker: PhantomData,
        }
    }

    #[inline]
    pub fn halign(mut self, align: HAlign) -> Self {
        self.placement.halign = align;
        self
    }

    #[inline]
    pub fn valign(mut self, align: VAlign) -> Self {
        self.placement.valign = align;
        self
    }

    #[inline]
    pub fn width(mut self, w: u32) -> Self {
        self.placement.width = Some(w);
        self
    }

    #[inline]
    pub fn height(mut self, h: u32) -> Self {
        self.placement.height = Some(h);
        self
    }

    #[inline]
    pub fn square(mut self, dim: u32) -> Self {
        self.placement.height = Some(dim);
        self.placement.width = Some(dim);
        self
    }

    /// Set a text label as the button content, centered in the button.
    #[inline]
    pub fn with_text(mut self, label: TextLabel) -> Self {
        let label = label.halign(HAlign::Center).valign(VAlign::Center);
        self.content = Some(ButtonContent::Text(label));
        self
    }

    /// Set an icon as the button content.
    #[inline]
    pub fn with_icon(mut self, icon: Icon) -> Self {
        self.content = Some(ButtonContent::Icon(icon));
        self
    }

    /// Set an icon with a text caption below it as the button content.
    ///
    /// The caption takes the bottom 30% of the button, the icon is centered above it.
    #[inline]
    pub fn with_icon_and_text(mut self, icon: Icon, label: TextLabel) -> Self {
        let label = label.halign(HAlign::Center).valign(VAlign::Center);
        self.content = Some(ButtonContent::IconText(icon, label));
        self
    }

    #[inline]
    pub fn fill(mut self, icon: Icon) -> Self {
        self.fill = Some(icon);
        self
    }

    #[inline]
    pub fn hover_fill(mut self, icon: Icon) -> Self {
        self.hover = Some(icon);
        self
    }

    #[inline]
    pub fn click_fill(mut self, icon: Icon) -> Self {
        self.pressed = Some(icon);
        self
    }

    /// Register a callback that produces an event `E` when the button is clicked.
    #[inline]
    pub fn on_click(mut self, f: impl Fn(&Context, &S) -> E + 'static) -> Self {
        self.on_click_fn = Some(Box::new(f));
        self
    }

    /// Register a callback that produces an event `E` when the button is clicked.
    #[inline]
    pub fn on_click_out(mut self, f: impl Fn(&Context, &S) -> Out<S, E> + 'static) -> Self {
        self.on_click_fn_out = Some(Box::new(f));
        self
    }

    /// Set the scale of the content icon relative to the button size (default: `0.8`).
    pub fn content_scale(mut self, scale: f32) -> Self {
        self.content_scale = scale.clamp(0.0, 1.0);
        self
    }

    fn fire(&self, ctx: &Context, state: &S) -> Out<S, E> {
        let mut out = Vec::new();
        if let Some(f) = &self.on_click_fn {
            let event = f(ctx, state);
            out.push(Out::FutEvent(vec![Box::new(async move { event })]));
        }
        if let Some(f) = &self.on_click_fn_out {
            out.push(f(ctx, state));
        }
        merge_outs(out.into_iter())
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x as f64
            && x < (self.x + self.width) as f64
            && y >= self.y as f64
            && y < (self.y + self.height) as f64
    }

    fn layout_content(&mut self, queue: &wgpu::Queue) {
        let (x, y, w, h, scale) = (self.x, self.y, self.width, self.height, self.content_scale);
        match &mut self.content {
            Some(ButtonContent::Icon(icon)) => {
                Self::layout_icon(icon, x, y, w, h, scale, queue);
            }
            Some(ButtonContent::Text(label)) => {
                Layout::resolve(label, x, y, w, h, queue);
            }
            Some(ButtonContent::IconText(icon, label)) => {
                let caption_h = (h as f32 * CAPTION_SHARE) as u32;
                let icon_area_h = h - caption_h;
                // Keep the icon square inside the area above the caption.
                let side = w.min(icon_area_h);
                let icon_x = x + (w - side) / 2;
                let icon_y = y + (icon_area_h - side) / 2;
                Self::layout_icon(icon, icon_x, icon_y, side, side, scale, queue);
                Layout::resolve(label, x, y + icon_area_h, w, caption_h, queue);
            }
            None => {}
        }
    }

    /// Scales the icon by `scale` and centers it in the given area.
    fn layout_icon(
        icon: &mut Icon,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        scale: f32,
        queue: &wgpu::Queue,
    ) {
        let icon_w = (w as f32 * scale) as u32;
        let icon_h = (h as f32 * scale) as u32;
        icon.width_px = icon_w;
        icon.height_px = icon_h;
        icon.set_position(x + (w - icon_w) / 2, y + (h - icon_h) / 2, queue);
    }

    fn layout_fill(&self, icon: Option<Icon>, queue: &wgpu::Queue) -> Option<Icon> {
        let mut icon = icon?;
        icon.width_px = self.width;
        icon.height_px = self.height;
        icon.set_position(self.x, self.y, queue);
        Some(icon)
    }
}

impl<S: 'static, E: Send + 'static> Layout for Button<S, E> {
    fn resolve(
        &mut self,
        parent_x: u32,
        parent_y: u32,
        parent_w: u32,
        parent_h: u32,
        queue: &wgpu::Queue,
    ) {
        let (x, y, w, h) = self
            .placement
            .resolve(parent_x, parent_y, parent_w, parent_h);
        self.x = x;
        self.y = y;
        self.width = w;
        self.height = h;

        self.layout_content(queue);
        let fill = self.fill.take();
        self.fill = self.layout_fill(fill, queue);
        let hover = self.hover.take();
        self.hover = self.layout_fill(hover, queue);
        let pressed = self.pressed.take();
        self.pressed = self.layout_fill(pressed, queue);
    }
}

impl<S: 'static, E: Send + 'static> GraphicsFlow<S, E> for Button<S, E> {
    fn on_init(&mut self, ctx: &mut Context, _: &mut S) -> Out<S, E> {
        self.init(ctx);
        Out::Empty
    }

    fn on_update(&mut self, ctx: &Context, state: &mut S, _dt: Duration) -> Out<S, E> {
        let pos = ctx.mouse.coords;
        let hovered = self.contains(pos.x, pos.y);
        let is_pressed = matches!(ctx.mouse.pressed, MouseButtonState::Left);

        self.visual_state = match (hovered, is_pressed) {
            (true, true) => VisualState::Pressed,
            (true, false) => VisualState::Hovered,
            (false, _) => VisualState::Normal,
        };

        let clicked = self.was_pressed && !is_pressed && hovered;
        self.was_pressed = is_pressed && hovered;
        if clicked {
            return self.fire(ctx, state);
        }
        Out::Empty
    }

    fn on_render<'pass>(&self) -> Render<'_, 'pass> {
        let bind_group = match self.visual_state {
            VisualState::Normal => {
                if let Some(fill) = &self.fill {
                    GraphicsFlow::<S, E>::on_render(fill)
                } else {
                    Render::None
                }
            }
            VisualState::Hovered => {
                if let Some(hover) = &self.hover {
                    GraphicsFlow::<S, E>::on_render(hover)
                } else {
                    Render::None
                }
            }
            VisualState::Pressed => {
                if let Some(pressed) = &self.pressed {
                    GraphicsFlow::<S, E>::on_render(pressed)
                } else {
                    Render::None
                }
            }
        };

        match &self.content {
            Some(content) => {
                let content_render = match content {
                    ButtonContent::Text(label) => label.render(),
                    ButtonContent::Icon(icon) => GraphicsFlow::<S, E>::on_render(icon),
                    ButtonContent::IconText(icon, label) => Render::Composed(vec![
                        GraphicsFlow::<S, E>::on_render(icon),
                        label.render(),
                    ]),
                };
                Render::Composed(vec![bind_group, content_render])
            }
            None => bind_group,
        }
    }
}
