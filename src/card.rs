use crate::canvas::OpacityPaint;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{blue, red, white};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{StatefulInteractiveElement as _, *};

pub const MD_SAMPLE: &str = r#"# Markdown 示例

一段普通文字，包含 **粗体**、*斜体* 和 `inline code`。

## 列表

- 第一项
- 第二项
  - 嵌套项

## 代码块

```rust
fn main() {
    println!("Hello, gpui-kit!");
}
```

> 引用块：TextView 默认配置渲染 Markdown。
"#;

pub const CARD_WIDTH: f32 = 380.;

/// 最小卡片尺寸 (宽, 高)，世界像素。
pub const MIN_CARD_SIZE: (Pixels, Pixels) = (px(120.), px(80.));

pub struct CanvasItem {
    pub world_pos: Point<Pixels>,
    pub view: Entity<CardView>,
}

/// 卡片内的独立色块视图，配合 `Entity::cached` + [`OpacityPaint`] 在拖动透明度滑块时复用缓存。
struct ColorSwatchView;

impl Render for ColorSwatchView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .rounded_md()
            .bg(rgb(0x10b981))
            .border_1()
            .border_color(rgb(0x047857))
    }
}

pub struct CardView {
    button_red: bool,
    editing: bool,
    markdown: SharedString,
    textarea_state: Option<Entity<TextareaState>>,
    /// `layout_as_root` 得到的 border-box。有值后才走 `Entity::cached`。
    pub resolved: Option<Size<Pixels>>,
    /// 卡片根节点样式；悬停时在 `on_hover` 里改 `border_color`。
    card_style: StyleRefinement,
    /// 用户拖拽后的固定 border-box 尺寸；`None` 时宽度取 `CARD_WIDTH`、高度由内容决定。
    fixed_size: Option<Size<Pixels>>,
    swatch_view: Entity<ColorSwatchView>,
}

impl CardView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut card_style = StyleRefinement::default();
        card_style.border_color = Some(red(500));
        let swatch_view = cx.new(|_| ColorSwatchView);

        Self {
            button_red: true,
            editing: false,
            markdown: MD_SAMPLE.into(),
            textarea_state: None,
            resolved: None,
            card_style,
            fixed_size: None,
            swatch_view,
        }
    }

    /// 在展示态与编辑态之间切换；切回展示态时同步文本内容，切入编辑态时按需创建 `TextareaState`。
    fn toggle_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing {
            if let Some(state) = &self.textarea_state {
                self.markdown = state.read(cx).value();
            }
            self.editing = false;
        } else {
            let md = self.markdown.clone();
            self.textarea_state.get_or_insert_with(|| {
                cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .default_value(md)
                        .auto_grow(1, 100)
                })
            });
            self.editing = true;
        }
        cx.notify();
    }

    /// 写入新的固定尺寸。尺寸已知，直接更新 `resolved`，无需再测量；只重绘这一张卡片。
    pub fn resize(&mut self, size: Size<Pixels>, cx: &mut Context<Self>) {
        self.fixed_size = Some(size);
        self.resolved = Some(size);
        cx.notify();
    }

    pub fn set_hovered(&mut self, hovered: bool) {
        self.card_style.border_color = Some(if hovered { red(300) } else { red(500) });
    }

    pub fn bg_color(&self) -> Hsla {
        if self.button_red { red(500) } else { blue(500) }
    }

    pub fn border_color(&self) -> Hsla {
        self.card_style.border_color.unwrap_or(red(500))
    }

    /// 卡片主体在壳容器中的缓存布局样式：占满剩余高度，不触发内部测量。
    pub fn cached_body_style() -> StyleRefinement {
        let mut style = StyleRefinement::default();
        style.flex_grow = Some(1.0);
        style.flex_shrink = Some(1.0);
        style.flex_basis = Some(px(0.).into());
        style.min_size.height = Some(px(0.).into());
        style.size.width = Some(relative(1.).into());
        style
    }

    /// 卡片内色块的固定缓存样式。
    pub fn swatch_style() -> StyleRefinement {
        let mut style = StyleRefinement::default();
        style.size.width = Some(relative(1.).into());
        style.size.height = Some(px(28.).into());
        style
    }
}

/// 渲染非缓存的卡片外壳：将背景层、主体内容（cached）与色块（cached）隔离，
/// 使 HUD 拖动背景/色块透明度时通过 [`OpacityPaint`] 后处理且不触发任何子视图缓存失效。
pub fn render_card_shell(
    view: Entity<CardView>,
    bg_opacity: f32,
    swatch_opacity: f32,
    on_hover_notify: impl Fn(&mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let card = view.read(cx);
    let resolved = card.resolved;
    let fixed_size = card.fixed_size;
    let bg_color = card.bg_color();
    let border_color = card.border_color();
    let swatch_view = card.swatch_view.clone();

    let body = match resolved {
        Some(_) => view
            .clone()
            .cached(CardView::cached_body_style())
            .into_any_element(),
        None => view.clone().into_any_element(),
    };

    let view_for_hover = view.clone();
    div()
        .id(("card", view.entity_id()))
        .relative()
        .w(fixed_size.or(resolved).map_or(px(CARD_WIDTH), |s| s.width))
        .when_some(fixed_size.or(resolved), |this, s| {
            this.h(s.height).overflow_hidden()
        })
        .flex()
        .flex_col()
        .gap_3()
        .p_4()
        .rounded_md()
        .border_5()
        .border_color(border_color)
        .on_hover(move |hovered, _, cx| {
            view_for_hover.update(cx, |card, _| {
                card.set_hovered(*hovered);
            });
            on_hover_notify(cx);
        })
        .child(
            div().absolute().inset_0().child(
                OpacityPaint::new(
                    bg_opacity,
                    div().size_full().rounded_sm().bg(bg_color),
                )
                .size_full(),
            ),
        )
        .child(body)
        .child(
            OpacityPaint::new(
                swatch_opacity,
                swatch_view.cached(CardView::swatch_style()),
            )
            .w_full(),
        )
}

impl Render for CardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let button_color = self.bg_color();
        let button_style = ButtonCustomVariant::new(cx)
            .color(button_color)
            .foreground(white())
            .hover(button_color)
            .active(button_color);

        div()
            .w_full()
            .when(self.resolved.is_some(), |this| this.h_full())
            .flex()
            .flex_col()
            .gap_3()
            .child(if self.editing {
                let state = self
                    .textarea_state
                    .as_ref()
                    .expect("textarea_state initialized when editing");
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(Textarea::new(state).w_full())
                    .into_any_element()
            } else {
                // textview的文本选择状态更新会将所有的卡片标记dirty，导致大量重复全量刷新
                TextView::markdown(("md-canvas-demo", cx.entity_id()), self.markdown.clone())
                    .selectable(false)
                    .into_any_element()
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("color-toggle-0")
                            .flex_1()
                            .custom(button_style)
                            .label("切换颜色")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.button_red = !this.button_red;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("mode-toggle-0")
                            .flex_1()
                            .custom(button_style)
                            .label(if self.editing { "展示" } else { "编辑" })
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_edit(window, cx);
                            })),
                    ),
            )
    }
}
