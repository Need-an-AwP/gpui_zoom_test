use crate::canvas::{Camera, CanvasElement, CanvasFrame, ResizeAxis, SelectionOverlay};
use crate::card::{CanvasItem, MIN_CARD_SIZE, render_card_shell};
use crate::hud::{
    CardOption, CardSelectState, HudOpacityControls, ZoomOption, ZoomSelectState,
    build_card_select, build_opacity_slider, build_zoom_select, build_zoom_slider, camera_hud,
};
use gpui_fps::fps_monitor;
use gpui_kit::component::searchable_list::SearchableVec;
use gpui_kit::component::select::SelectEvent;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::*;
#[cfg(not(target_family = "wasm"))]
use std::time::Instant;
#[cfg(target_family = "wasm")]
use web_time::Instant;

#[derive(Clone, Copy)]
struct ResizeDrag {
    axis: ResizeAxis,
    index: usize,
    start_mouse: Point<Pixels>,
    start_size: Size<Pixels>,
}

/// 卡片拖动手势快照（参考 span：在世界坐标系保存抓取偏移，缩放/平移中不漂移）。
#[derive(Clone, Copy)]
struct MoveDrag {
    index: usize,
    /// 抓取点相对卡片世界原点的世界坐标偏移。
    grab_offset: Point<Pixels>,
}

pub struct CanvasWorkspace {
    camera: Camera,
    /// 最近一帧的窗口客户区，选择卡片时用来对准视口中心。
    viewport_size: Size<Pixels>,
    /// 相机 HUD 里的卡片选择器。单向数据流：选择 -> 相机，相机变化不会回写选择器。
    card_select: Entity<CardSelectState>,
    /// 相机 HUD 里的缩放滑块。双向数据流：滑块 <-> 相机。
    zoom_slider: Entity<SliderState>,
    /// 相机 HUD 里的卡片透明度滑块，通过 `CanvasElement::opacity` 控制示例卡片整体透明度。
    opacity_slider: Entity<SliderState>,
    card_opacity: f32,
    /// 相机 HUD 里的卡片背景透明度滑块，通过外壳 `OpacityPaint` 控制所有卡片背景透明度。
    bg_opacity_slider: Entity<SliderState>,
    bg_opacity: f32,
    /// 相机 HUD 里的卡片色块透明度滑块，通过外壳 `OpacityPaint` 控制所有卡片内部色块透明度。
    swatch_opacity_slider: Entity<SliderState>,
    swatch_opacity: f32,
    /// 相机 HUD 里的缩放预设选择器。单向触发：选中 -> 曲线缩放动画。
    zoom_select: Entity<ZoomSelectState>,
    _subscriptions: [Subscription; 6],
    drag_start: Option<(Point<Pixels>, Point<Pixels>)>,
    items: Vec<CanvasItem>,
    selected_index: Option<usize>,
    resizing: Option<ResizeDrag>,
    dragging_card: Option<MoveDrag>,
}

impl CanvasWorkspace {
    pub fn new(
        items: Vec<CanvasItem>,
        grid_cols: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let card_select = build_card_select(items.len(), grid_cols, window, cx);
        let zoom_slider = build_zoom_slider(1.0, cx);
        let opacity_slider = build_opacity_slider(1.0, cx);
        let bg_opacity_slider = build_opacity_slider(0.5, cx);
        let swatch_opacity_slider = build_opacity_slider(1.0, cx);
        let zoom_select = build_zoom_select(window, cx);
        let card_sub = cx.subscribe(
            &card_select,
            |this, _, event: &SelectEvent<SearchableVec<CardOption>>, cx| {
                let SelectEvent::Confirm(Some(index)) = event else {
                    return;
                };
                this.move_camera_to_card(*index, cx);
                cx.notify();
            },
        );
        let zoom_slider_sub = cx.subscribe(&zoom_slider, |this, _, event: &SliderEvent, cx| {
            let SliderEvent::Change(value) = event else {
                return;
            };
            this.camera
                .zoom_to(value.end(), this.viewport_size.center());
            cx.notify();
        });
        let opacity_slider_sub =
            cx.subscribe(&opacity_slider, |this, _, event: &SliderEvent, cx| {
                let SliderEvent::Change(value) = event else {
                    return;
                };
                this.card_opacity = value.end().clamp(0.0, 1.0);
                cx.notify();
            });
        let bg_opacity_slider_sub =
            cx.subscribe(&bg_opacity_slider, |this, _, event: &SliderEvent, cx| {
                let SliderEvent::Change(value) = event else {
                    return;
                };
                this.bg_opacity = value.end().clamp(0.0, 1.0);
                cx.notify();
            });
        let swatch_opacity_slider_sub =
            cx.subscribe(&swatch_opacity_slider, |this, _, event: &SliderEvent, cx| {
                let SliderEvent::Change(value) = event else {
                    return;
                };
                this.swatch_opacity = value.end().clamp(0.0, 1.0);
                cx.notify();
            });
        let zoom_select_sub = cx.subscribe(
            &zoom_select,
            |this, _, event: &SelectEvent<SearchableVec<ZoomOption>>, cx| {
                let SelectEvent::Confirm(Some(zoom)) = event else {
                    return;
                };
                this.camera
                    .animate_zoom_to(*zoom, this.viewport_size.center());
                cx.notify();
            },
        );
        Self {
            card_select,
            zoom_slider,
            opacity_slider,
            card_opacity: 1.0,
            bg_opacity_slider,
            bg_opacity: 0.5,
            swatch_opacity_slider,
            swatch_opacity: 1.0,
            zoom_select,
            _subscriptions: [
                card_sub,
                zoom_slider_sub,
                opacity_slider_sub,
                bg_opacity_slider_sub,
                swatch_opacity_slider_sub,
                zoom_select_sub,
            ],
            camera: Camera::new(1.0, Point::default()),
            viewport_size: window.viewport_size(),
            drag_start: None,
            items,
            selected_index: Some(0),
            resizing: None,
            dragging_card: None,
        }
    }

    /// 屏幕坐标 → 世界坐标，与渲染使用同一份 `pan` 和 `zoom`。
    fn screen_to_world(&self, screen: Point<Pixels>, window: &Window) -> Point<Pixels> {
        (screen - self.camera.pan(window)) / self.camera.zoom()
    }

    /// 世界坐标命中测试（参考 span）：后绘制（更靠上）的卡片优先，尚未测量尺寸的卡片不参与命中。
    fn hit_test_card(&self, screen: Point<Pixels>, window: &Window, cx: &App) -> Option<usize> {
        let world = self.screen_to_world(screen, window);
        self.items.iter().enumerate().rev().find_map(|(index, item)| {
            let size = item.view.read(cx).resolved?;
            let local = world - item.world_pos;
            let inside = local.x >= Pixels::ZERO
                && local.y >= Pixels::ZERO
                && local.x <= size.width
                && local.y <= size.height;
            inside.then_some(index)
        })
    }

    /// 检查屏幕点是否落在当前选中卡片的缩放手柄热区（右侧/下侧 8px 边带），避免 Capture 阶段抢占缩放。
    fn is_on_selected_resize_handle(&self, screen: Point<Pixels>, window: &Window, cx: &App) -> bool {
        let Some(idx) = self.selected_index else {
            return false;
        };
        let Some(item) = self.items.get(idx) else {
            return false;
        };
        let Some(resolved) = item.view.read(cx).resolved else {
            return false;
        };
        let zoom = self.camera.zoom();
        let pan = self.camera.pan(window);
        let left = item.world_pos.x * zoom + pan.x;
        let top = item.world_pos.y * zoom + pan.y;
        let right = left + resolved.width * zoom;
        let bottom = top + resolved.height * zoom;
        let half = px(4.);
        let on_right = screen.x >= right - half
            && screen.x <= right + half
            && screen.y >= top
            && screen.y <= bottom;
        let on_bottom = screen.y >= bottom - half
            && screen.y <= bottom + half
            && screen.x >= left
            && screen.x <= right;
        on_right || on_bottom
    }

    /// 开始拖动指定下标的卡片，记录抓取点相对卡片原点的世界偏移。
    fn start_card_drag(&mut self, index: usize, mouse_pos: Point<Pixels>, window: &Window) {
        let Some(item) = self.items.get(index) else {
            return;
        };
        let grab_offset = self.screen_to_world(mouse_pos, window) - item.world_pos;
        self.dragging_card = Some(MoveDrag { index, grab_offset });
    }

    /// 选中卡片并平移相机，使卡片中心落在视口中心；缩放保持不变。尺寸尚未测量则只选中、不移动。
    fn move_camera_to_card(&mut self, index: usize, cx: &App) {
        let Some(item) = self.items.get(index) else {
            return;
        };
        self.selected_index = Some(index);
        let Some(size) = item.view.read(cx).resolved else {
            return;
        };
        let card_center = item.world_pos + size.center();
        self.camera
            .animate_center_on_world_point(card_center, self.viewport_size);
    }

    /// 解析文本并设置 pan.x；非法输入忽略。
    #[allow(dead_code)]
    fn commit_hud_x(&mut self, text: &str, window: &Window, cx: &mut Context<Self>) {
        if let Ok(val) = text.trim().parse::<f32>() {
            if val.is_finite() {
                let pan = self.camera.pan(window);
                self.camera.pan_to(point(px(val), pan.y));
            }
        }
        cx.notify();
    }

    /// 解析文本并设置 pan.y；非法输入忽略。
    #[allow(dead_code)]
    fn commit_hud_y(&mut self, text: &str, window: &Window, cx: &mut Context<Self>) {
        if let Ok(val) = text.trim().parse::<f32>() {
            if val.is_finite() {
                let pan = self.camera.pan(window);
                self.camera.pan_to(point(pan.x, px(val)));
            }
        }
        cx.notify();
    }

    /// 将当前相机缩放同步回 HUD 滑块；仅在外部修改缩放且值有变化时更新，避免反馈循环与无效重绘。
    fn sync_zoom_slider(&self, window: &mut Window, cx: &mut Context<Self>) {
        let zoom = self.camera.zoom();
        self.zoom_slider.update(cx, |state, cx| {
            if (state.value().end() - zoom).abs() > f32::EPSILON {
                state.set_value(zoom, window, cx);
            }
        });
    }

    /// 解析文本并以窗口中心为锚点缩放；非法输入忽略。
    #[allow(dead_code)]
    fn commit_hud_zoom(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Ok(val) = text.trim().parse::<f32>() {
            if val.is_finite() {
                let anchor = window.viewport_size().center();
                self.camera.zoom_to(val, anchor);
                self.sync_zoom_slider(window, cx);
            }
        }
        cx.notify();
    }
}

impl Render for CanvasWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tick = self.camera.tick(Instant::now());
        if tick.animating {
            window.request_animation_frame();
        }
        if tick.zoom_changed {
            self.sync_zoom_slider(window, cx);
        }
        self.viewport_size = window.viewport_size();
        let zoom = self.camera.zoom();
        let pan = self.camera.pan(window);

        div()
            .font_family(gpui_kit::component::Theme::global(cx).font_family.clone())
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                div()
                    .relative()
                    .size_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .bg(canvas_grid(
                        rgb(0xf4f4f5),
                        rgba(0x0000001f),
                        if zoom > 0.5 { 80.0 * zoom } else { 40.0 * zoom },
                        1.0,
                        pan.x.as_f32(),
                        pan.y.as_f32(),
                    ))
                    // .when(is_dragging, |this| this.cursor(CursorStyle::Crosshair))// not working on windows
                    // .on_mouse_down(
                    //     MouseButton::Left,
                    //     cx.listener(|_, _, window, cx| {
                    //         window.blur(cx);
                    //     }),
                    // )
                    .capture_any_mouse_down(cx.listener(
                        |this, event: &MouseDownEvent, window, cx| {
                            if event.button == MouseButton::Middle {
                                window.blur(cx);
                                let pan = this.camera.pan(window);
                                this.camera.pan_to(pan);
                                this.drag_start = Some((event.position, pan));
                                cx.stop_propagation();
                                cx.notify();
                                return;
                            }
                            if event.button != MouseButton::Left {
                                return;
                            }
                            if this.is_on_selected_resize_handle(event.position, window, cx) {
                                return;
                            }
                            let Some(index) = this.hit_test_card(event.position, window, cx) else {
                                return;
                            };
                            if this.selected_index != Some(index) {
                                this.selected_index = Some(index);
                                cx.stop_propagation();
                                cx.notify();
                            }
                        },
                    ))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            if this.dragging_card.is_some() || this.resizing.is_some() {
                                return;
                            }
                            if let Some(index) = this.hit_test_card(event.position, window, cx) {
                                this.start_card_drag(index, event.position, window);
                                return;
                            }
                            window.blur(cx);
                            if this.selected_index.take().is_some() {
                                cx.notify();
                            }
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Middle,
                        cx.listener(|this, _event: &MouseUpEvent, _, cx| {
                            this.drag_start = None;
                            cx.notify();
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Middle,
                        cx.listener(|this, _event: &MouseUpEvent, _, cx| {
                            this.drag_start = None;
                            cx.notify();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _event: &MouseUpEvent, _, _| {
                            this.resizing = None;
                            this.dragging_card = None;
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _event: &MouseUpEvent, _, _| {
                            this.resizing = None;
                            this.dragging_card = None;
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                        if let Some(drag) = this.resizing {
                            if event.pressed_button != Some(MouseButton::Left) {
                                this.resizing = None;
                                return;
                            }
                            // 屏幕位移换算回世界位移；世界坐标 (world_pos) 不变，只改尺寸。
                            let delta = (event.position - drag.start_mouse) / this.camera.zoom();
                            let mut new_size = drag.start_size;
                            match drag.axis {
                                ResizeAxis::Right => {
                                    new_size.width =
                                        (drag.start_size.width + delta.x).max(MIN_CARD_SIZE.0);
                                }
                                ResizeAxis::Bottom => {
                                    new_size.height =
                                        (drag.start_size.height + delta.y).max(MIN_CARD_SIZE.1);
                                }
                            }
                            if let Some(item) = this.items.get(drag.index) {
                                let view = item.view.clone();
                                view.update(cx, |card, cx| card.resize(new_size, cx));
                            }
                            cx.notify();
                            return;
                        }
                        if let Some(drag) = this.dragging_card {
                            if event.pressed_button != Some(MouseButton::Left) {
                                this.dragging_card = None;
                                return;
                            }
                            let target = this.screen_to_world(event.position, window) - drag.grab_offset;
                            if let Some(item) = this.items.get_mut(drag.index) {
                                if item.world_pos != target {
                                    item.world_pos = target;
                                    cx.notify();
                                }
                            }
                            return;
                        }
                        if let Some((start_pos, start_pan)) = this.drag_start {
                            if event.pressed_button == Some(MouseButton::Middle) {
                                let new_pan = start_pan + (event.position - start_pos);
                                if this.camera.pan(window) != new_pan {
                                    this.camera.pan_to(new_pan);
                                    cx.notify();
                                }
                            } else {
                                this.drag_start = None;
                                cx.notify();
                            }
                        }
                    }))
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                        let delta_y = match event.delta {
                            ScrollDelta::Pixels(p) => p.y.as_f32(),
                            ScrollDelta::Lines(l) => {
                                if event.modifiers.control {
                                    l.y * 24.0
                                } else {
                                    l.y / 10.0 * 24.0
                                }
                            }
                        };
                        let factor = (1.0 + delta_y * 0.002).clamp(0.8, 1.25);
                        let k1 = this.camera.zoom() * factor;
                        this.camera.zoom_to(k1, event.position);
                        this.sync_zoom_slider(window, cx);
                        cx.notify();
                    }))
                    .child(
                        CanvasFrame::new(zoom, pan).children(self.items.iter().map(|item| {
                            let workspace = cx.entity();
                            let card = render_card_shell(
                                item.view.clone(),
                                self.bg_opacity,
                                self.swatch_opacity,
                                move |cx| {
                                    workspace.update(cx, |_, cx| cx.notify());
                                },
                                cx,
                            );
                            let view = item.view.clone();
                            CanvasElement::new(item.world_pos, card)
                                .opacity(self.card_opacity)
                                .on_measured(move |measured, cx| {
                                    // 只收下第一次内容测量。之后空缓存节点的回声尺寸不再回写。
                                    if view.read(cx).resolved.is_some() {
                                        return false;
                                    }
                                    view.update(cx, |card, _cx| {
                                        card.resolved = Some(measured);
                                    });
                                    true
                                })
                        })),
                    )
                    .children(self.selected_index.and_then(|idx| {
                        let item = self.items.get(idx)?;
                        let resolved = item.view.read(cx).resolved?;
                        let this = cx.entity();
                        Some(
                            SelectionOverlay::new(item.world_pos, resolved, zoom, pan)
                                .on_resize_start(move |axis, event, _, cx| {
                                    this.update(cx, |this, _| {
                                        this.resizing = Some(ResizeDrag {
                                            axis,
                                            index: idx,
                                            start_mouse: event.position,
                                            start_size: resolved,
                                        });
                                    });
                                }),
                        )
                    })),
            )
            .child(
                div().absolute().top_0().right_0().child(
                    fps_monitor(window, cx)
                        .frame_budget(std::time::Duration::from_secs_f32(1.0 / 60.0)),
                ),
            )
            .child(camera_hud(
                window,
                &self.camera,
                HudOpacityControls {
                    card_opacity: self.card_opacity,
                    card_slider: &self.opacity_slider,
                    bg_opacity: self.bg_opacity,
                    bg_slider: &self.bg_opacity_slider,
                    swatch_opacity: self.swatch_opacity,
                    swatch_slider: &self.swatch_opacity_slider,
                },
                &self.zoom_slider,
                &self.zoom_select,
                &self.card_select,
            ))
    }
}
