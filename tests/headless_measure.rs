//! 下游 `span-core` 无头单卡测量闭环验证测试。
//!
//! 本测试直接镜像 `span-core::measure::GpuiCardMeasurer` 的调用路径：
//! `HeadlessAppContext` + `CosmicTextSystem` + `gpui_kit::init` + `TextViewState::markdown`
//! + `TextView::new(&state)` + `Window::measure_layout_at_scale(1.0, ...)` + `solve_auto_width`。

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use gpui::HeadlessAppContext;
use gpui_kit::component::Theme;
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::{
    AnyElement, App, AppContext as _, AvailableSpace, EmptyView, IntoElement as _,
    ParentElement as _, Pixels, Size, Styled as _, Window, div, px, size,
};
use gpui_renderer_wgpu::CosmicTextSystem;

#[derive(Clone, Copy, Debug)]
struct AutoWidthSpec {
    min_width: Pixels,
    max_width: Pixels,
    target_aspect_ratio: f32,
}

const TEXT_BLOCK_AUTO_WIDTH: AutoWidthSpec = AutoWidthSpec {
    min_width: px(220.),
    max_width: px(860.),
    target_aspect_ratio: 1.5,
};

const AUTO_WIDTH_CONVERGE_PX: f32 = 12.0;
const AUTO_WIDTH_MAX_ITERS: usize = 6;

const SAMPLE_SHORT: &str = "短标题";

const SAMPLE_MEDIUM_MARKDOWN: &str = "\
# Span 无头排版验证

这是一段中英文混排的 **Markdown** 正文，用于验证 `CosmicTextSystem` + Taffy 在无头环境下的精确尺寸求解。

- 支持列表缩进与自动折行
- 支持 `inline code` 与 **加粗** / *斜体*
- 支持 Emoji 🚀 验证回退链路
";

const SAMPLE_LONG_MARKDOWN: &str = "\
## 架构原则与空间不变量

在无限画布场景下，卡片的外框尺寸必须由 Markdown 排版引擎在数据变更当场同步求解，确保无头云端与浏览器端算出完全一致的终态包围盒。

### 关键约束

1. **零估算漂移**：两端共享字面意义上同一套 `gpui` + `gpui-base` `TextView` 与 `CosmicTextSystem`。
2. **隔离测量**：帧外测量在独立 `TaffyLayoutEngine` 中以固定 `scale_factor = 1.0` 运行，绝不破坏主窗口的布局缓存。
3. **碰撞与连线**：拿到确定宽高后再执行 `auto_place`、`resolve_overlaps` 与 `pick_auto_anchors`。

```rust
pub trait CardMeasurer {
    fn measure_markdown(&mut self, text: &str) -> (f32, f32);
}
```

最后一段较长的中文说明文字用于测试多行折行在高分屏（1.25x / 1.5x / 2.0x）与 1.0x 逻辑像素网格下的高度收敛表现，避免在 `overflow_hidden` 外壳下出现末行裁切。
";

fn load_noto_fonts(cx: &App) {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let font_rel_paths = [
        "web/fonts/Noto_Sans/static/NotoSans-Regular.ttf",
        "web/fonts/Noto_Sans/static/NotoSans-Italic.ttf",
        "web/fonts/Noto_Sans/static/NotoSans-SemiBold.ttf",
        "web/fonts/Noto_Sans/static/NotoSans-Bold.ttf",
        "web/fonts/Noto_Sans_SC/static/NotoSansSC-Regular.ttf",
        "web/fonts/Noto_Sans_SC/static/NotoSansSC-Bold.ttf",
        "web/fonts/Noto_Color_Emoji/NotoColorEmoji-Regular.ttf",
    ];

    let fonts: Vec<Cow<'static, [u8]>> = font_rel_paths
        .iter()
        .map(|rel| {
            let path = manifest_dir.join(rel);
            let bytes = std::fs::read(&path)
                .unwrap_or_else(|err| panic!("failed to read font {}: {err}", path.display()));
            Cow::Owned(bytes)
        })
        .collect();

    cx.text_system()
        .add_fonts(fonts)
        .expect("failed to register Noto fonts into CosmicTextSystem");
}

fn setup_headless() -> (HeadlessAppContext, gpui::WindowHandle<EmptyView>) {
    let text_system = Arc::new(CosmicTextSystem::new("Noto Sans SC"));
    let mut ctx = HeadlessAppContext::new(text_system);
    ctx.update(|cx| {
        load_noto_fonts(cx);
        gpui_kit::init(cx);
        let theme = Theme::global_mut(cx);
        theme.font_family = "Noto Sans SC".into();
        theme.mono_font_family = "Noto Sans".into();
    });
    let window = ctx
        .open_window(size(px(1280.), px(720.)), |_, cx| cx.new(|_| EmptyView))
        .expect("failed to open headless window");
    (ctx, window)
}

fn solve_auto_width(
    child: &mut AnyElement,
    spec: AutoWidthSpec,
    window: &mut Window,
    cx: &mut App,
) -> Size<Pixels> {
    let min_w = spec.min_width.as_f32().max(1.0);
    let max_w = spec.max_width.as_f32().max(min_w);
    let target_ratio = spec.target_aspect_ratio.max(0.1);

    let natural = child.layout_as_root(
        size(AvailableSpace::MaxContent, AvailableSpace::MaxContent),
        window,
        cx,
    );
    let nat_w = natural.width.as_f32();
    let nat_h = natural.height.as_f32().max(1.0);

    let mut measure_at = |w: f32| {
        child.layout_as_root(
            size(AvailableSpace::Definite(px(w)), AvailableSpace::MaxContent),
            window,
            cx,
        )
    };

    if nat_w <= min_w {
        return measure_at(min_w);
    }
    if nat_w <= max_w && (nat_w / nat_h) <= target_ratio {
        return measure_at(nat_w.ceil().max(min_w));
    }

    let mut lo = min_w;
    let mut hi = nat_w.min(max_w).ceil().max(min_w);
    let at_hi = measure_at(hi);
    if (at_hi.width.as_f32() / at_hi.height.as_f32().max(1.0)) <= target_ratio {
        return at_hi;
    }

    let mut last_w = hi;
    let mut last_size = at_hi;
    for _ in 0..AUTO_WIDTH_MAX_ITERS {
        if hi - lo <= AUTO_WIDTH_CONVERGE_PX {
            break;
        }
        let mid = ((lo + hi) * 0.5).round();
        if mid <= lo || mid >= hi {
            break;
        }
        let measured = measure_at(mid);
        last_w = mid;
        last_size = measured;
        let ratio = measured.width.as_f32() / measured.height.as_f32().max(1.0);
        if ratio < target_ratio {
            lo = mid;
        } else {
            hi = mid;
        }
    }

    let final_w = hi.ceil().clamp(min_w, max_w);
    if (last_w - final_w).abs() > 0.5 {
        measure_at(final_w)
    } else {
        last_size
    }
}

/// 与 `span-core::measure::GpuiCardMeasurer` 完全同构的单卡同步测量函数。
fn measure_markdown_card(
    markdown: &str,
    spec: AutoWidthSpec,
    window: &mut Window,
    cx: &mut App,
) -> Size<Pixels> {
    let state = cx.new(|cx| TextViewState::markdown(markdown, cx));
    window.measure_layout_at_scale(1.0, cx, |window, cx| {
        let mut element = div()
            .border_2()
            .child(div().p_4().child(TextView::new(&state).selectable(false)))
            .into_any_element();
        let measured = solve_auto_width(&mut element, spec, window, cx);
        drop(element);
        measured
    })
}

#[test]
fn headless_measure_markdown_sizing_invariants() {
    let (mut ctx, window) = setup_headless();

    let (short_sz, med_sz, long_sz, med_repeat) = ctx
        .update_window(window.into(), |_, window, cx| {
            let short_sz = measure_markdown_card(SAMPLE_SHORT, TEXT_BLOCK_AUTO_WIDTH, window, cx);
            let med_sz =
                measure_markdown_card(SAMPLE_MEDIUM_MARKDOWN, TEXT_BLOCK_AUTO_WIDTH, window, cx);
            let long_sz =
                measure_markdown_card(SAMPLE_LONG_MARKDOWN, TEXT_BLOCK_AUTO_WIDTH, window, cx);
            let med_repeat =
                measure_markdown_card(SAMPLE_MEDIUM_MARKDOWN, TEXT_BLOCK_AUTO_WIDTH, window, cx);
            (short_sz, med_sz, long_sz, med_repeat)
        })
        .expect("update_window failed");

    eprintln!(
        "[headless_measure] short={:?}, medium={:?}, long={:?}",
        short_sz, med_sz, long_sz
    );

    assert!(
        (short_sz.width.as_f32() - TEXT_BLOCK_AUTO_WIDTH.min_width.as_f32()).abs() < 0.01,
        "short text should clamp to min_width, got {:?}",
        short_sz
    );
    assert!(short_sz.height.as_f32() > 36.0);

    for (name, sz) in [("medium", med_sz), ("long", long_sz)] {
        assert!(
            sz.width >= TEXT_BLOCK_AUTO_WIDTH.min_width
                && sz.width <= TEXT_BLOCK_AUTO_WIDTH.max_width,
            "{name} width out of range: {:?}",
            sz
        );
        assert!(sz.height.as_f32() > 60.0, "{name} height too small: {:?}", sz);
    }

    assert!(
        long_sz.width.as_f32() * long_sz.height.as_f32()
            > med_sz.width.as_f32() * med_sz.height.as_f32(),
        "long markdown should occupy more area than medium markdown"
    );
    assert_eq!(
        med_sz, med_repeat,
        "repeated headless measurement must be bitwise deterministic"
    );
}

#[test]
fn headless_measure_is_invariant_across_window_scale_factors() {
    let (mut ctx, window) = setup_headless();

    let mut baseline: Option<Size<Pixels>> = None;
    for host_scale in [1.0_f32, 1.25, 1.5, 2.0] {
        ctx.simulate_window_scale_factor_change(window.into(), host_scale);
        let (measured, restored_scale) = ctx
            .update_window(window.into(), |_, window, cx| {
                assert_eq!(window.scale_factor(), host_scale);
                let sz =
                    measure_markdown_card(SAMPLE_LONG_MARKDOWN, TEXT_BLOCK_AUTO_WIDTH, window, cx);
                (sz, window.scale_factor())
            })
            .expect("update_window failed");

        assert_eq!(
            restored_scale, host_scale,
            "measure_layout_at_scale must restore host window scale_factor"
        );
        if let Some(expected) = baseline {
            assert_eq!(
                measured, expected,
                "measured size drifted at host scale {host_scale}: got {:?}, expected {:?}",
                measured, expected
            );
        } else {
            baseline = Some(measured);
        }
    }
}

/// 验证在“只限制宽度、高度由 Taffy 自由撑开”的前提下，跨多种 DPI 与极限内容场景的布局表现：
/// - 换行导致的高度拓展属于正常排版行为，但在任意极限条件下高度倍率不应达到 2.0x；
/// - 宽度取整误差保持在 1 个逻辑像素以内；
/// - 所有样例（包括 >4KB 触发后台异步解析的超大文档）都能测出非空内容高度。
#[test]
fn report_definite_width_height_delta_across_dpi() {
    let (mut ctx, window) = setup_headless();

    let scales = [1.0_f32, 1.1, 1.25, 1.333, 1.5, 1.75, 2.0, 2.5, 3.0];

    // ~3.6KB：贴近 TextViewState 4KB 同步解析上限的多节长文档
    let long_near_4kb = (0..3)
        .map(|i| format!("## 第 {} 节\n\n{}", i + 1, SAMPLE_LONG_MARKDOWN))
        .collect::<Vec<_>>()
        .join("\n\n");

    // ~7.5KB：超过 4KB 阈值（走后台异步解析）的超大文档
    let ultra_long_8kb = (0..7)
        .map(|i| format!("## 章节 {}\n\n{}", i + 1, SAMPLE_LONG_MARKDOWN))
        .collect::<Vec<_>>()
        .join("\n\n");

    // 60 条密集等长列表：专门触发临界宽度集体折行的最坏场景
    let dense_60_items = (1..=60)
        .map(|i| {
            if i % 10 == 1 {
                format!(
                    "\n### 分组 {}\n- 条目 {i}：`item_{i}` 密度测试 **bold**",
                    i / 10 + 1
                )
            } else {
                format!("- 条目 {i}：`item_{i}` 中英文混排密度测试")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    // 极窄奇数宽（221px）高频折行 + 中英代码 Emoji 混排
    let narrow_wrap = "\
这是一段用于极端窄宽度高频折行测试的长文本，包含 English words、`inline_code_identifier`、**加粗重点**、*斜体说明* 以及 Emoji 🚀✨，连续重复多遍以放大像素对齐和折行边界偏差。\n\n\
这是一段用于极端窄宽度高频折行测试的长文本，包含 English words、`inline_code_identifier`、**加粗重点**、*斜体说明* 以及 Emoji 🚀✨，连续重复多遍以放大像素对齐和折行边界偏差。\n\n\
- 列表项一：超长连续内容在 `221px` 奇数宽度下会高频折行，并在 `1.25x / 1.333x / 1.5x / 1.75x` 下产生宽度向零舍入。\n\
- 列表项二：观察不定高模式下换行撑开的最大高度倍率。";

    // 极宽（860px）大代码块 + 引用 + 长段落
    let wide_code_and_quote = "\
# 宽卡片极限布局测试

> 引用块嵌套长文本：在 `max_width = 860px` 的宽幅卡片下，长段落、代码块与列表混合排版，检验不同 DPI 下的行宽与自由高度拓展表现。

```rust
pub fn measure_layout_at_scale<R>(
    &mut self,
    scale_factor: f32,
    cx: &mut App,
    f: impl FnOnce(&mut Self, &mut App) -> R,
) -> R {
    // isolated TaffyLayoutEngine + fixed scale_factor
    let result = f(self, cx);
    result
}
```

1. 第一条较长的宽幅说明文字，测试 `860px` 宽度下中英文混排、**加粗**、*斜体*、`inline_code` 与 Emoji 🚀 在高分屏下的自由折行行为。
2. 第二条较长的宽幅说明文字，确保不定高容器能够自然向下延展而不存在裁切问题。";

    // 创建 `TextViewState` 并确保 Markdown AST 解析已完全落盘，再进入后续的定宽不定高测量。
    let build_state = |ctx: &mut HeadlessAppContext, md: &str| {
        let state = ctx
            .update_window(window.into(), |_, _, cx| {
                cx.new(|cx| TextViewState::markdown(md, cx))
            })
            .expect("create TextViewState failed");
        // `gpui-base` 的 `TextViewState::markdown` 对首次全量解析设有同步阈值
        // (`MAX_SYNC_FULL_REPLACE_BYTES = 4 * 1024`，见 `patches/gpui-base/src/text/state.rs`)：
        // - 当源文本 <= 4KB 时，会在 `TextViewState::markdown` 内直接同步解析完成；
        // - 当源文本 > 4KB（例如本测试里的 `ultra_long_async_8kb`）时，为避免阻塞 UI 线程，
        //   解析任务会被派发到 `background_executor` 异步执行，并通过前台回调写回 `ParsedDocument`。
        //   如果不等待该后台任务完成就直接测量，`TextView` 的文档内容仍为空，最终只会测出
        //   外框 `border_2() + p_4()` 的空壳高度（36px）。
        //
        // `ctx.run_until_parked()` 会驱动无头上下文的后台与前台执行器一直运行，直到所有已就绪的
        // 异步解析与状态回写任务全部完成并进入空闲（parked），从而保证测量的是完整的文档树。
        // （注意：对于 <= 4KB 的同步文档，此处基本是空转无额外开销。）
        ctx.run_until_parked();
        state
    };

    let measure_state_at = |ctx: &mut HeadlessAppContext,
                            state: &gpui::Entity<TextViewState>,
                            width: Pixels,
                            scale: f32| {
        ctx.update_window(window.into(), |_, window, cx| {
            window.measure_layout_at_scale(scale, cx, |window, cx| {
                let mut element = div()
                    .border_2()
                    .child(div().p_4().child(TextView::new(state).selectable(false)))
                    .into_any_element();
                let sz = element.layout_as_root(
                    size(AvailableSpace::Definite(width), AvailableSpace::MaxContent),
                    window,
                    cx,
                );
                drop(element);
                sz
            })
        })
        .expect("update_window failed")
    };

    let solve_width_for_state =
        |ctx: &mut HeadlessAppContext, state: &gpui::Entity<TextViewState>| {
            ctx.update_window(window.into(), |_, window, cx| {
                window.measure_layout_at_scale(1.0, cx, |window, cx| {
                    let mut element = div()
                        .border_2()
                        .child(div().p_4().child(TextView::new(state).selectable(false)))
                        .into_any_element();
                    let sz = solve_auto_width(&mut element, TEXT_BLOCK_AUTO_WIDTH, window, cx);
                    drop(element);
                    sz
                })
            })
            .expect("solve_auto_width failed")
        };

    let cases: Vec<(&str, &str, Option<Pixels>)> = vec![
        ("short_title", SAMPLE_SHORT, None),
        ("long_default", SAMPLE_LONG_MARKDOWN, None),
        ("long_near_4kb_sync", long_near_4kb.as_str(), None),
        ("ultra_long_async_8kb", ultra_long_8kb.as_str(), None),
        ("dense_60_items", dense_60_items.as_str(), None),
        ("narrow_221px_wrap", narrow_wrap, Some(px(221.))),
        ("wide_860px_code", wide_code_and_quote, Some(px(860.))),
    ];

    for (name, md, fixed_w) in cases {
        let state = build_state(&mut ctx, md);
        let base_1x = match fixed_w {
            Some(w) => measure_state_at(&mut ctx, &state, w, 1.0),
            None => solve_width_for_state(&mut ctx, &state),
        };
        let base_w = base_1x.width.as_f32();
        let base_h = base_1x.height.as_f32();
        assert!(
            base_h > 36.0,
            "[{name}] expected non-empty content height > 36px, got {base_h}"
        );

        eprintln!(
            "\n=== [{name}] ({} bytes) baseline 1.0x: w={base_w:.2} h={base_h:.2} ===",
            md.len()
        );

        let mut min_ratio = 1.0_f32;
        let mut max_ratio = 1.0_f32;
        for &scale in &scales {
            let at_scale = measure_state_at(&mut ctx, &state, base_1x.width, scale);
            let w_s = at_scale.width.as_f32();
            let h_s = at_scale.height.as_f32();
            let dh = h_s - base_h;
            let ratio = h_s / base_h;
            min_ratio = min_ratio.min(ratio);
            max_ratio = max_ratio.max(ratio);

            eprintln!(
                "  [dpi] scale={scale:<5.3} w={w_s:<6.2} h={h_s:<7.2} (delta_h={dh:+8.2}px, ratio={ratio:.3}x)"
            );

            assert!(
                (w_s - base_w).abs() <= 1.0,
                "[{name}] width drifted >1px at scale {scale}: {w_s} vs {base_w}"
            );
            assert!(
                ratio > 0.5 && ratio < 2.0,
                "[{name}] unconstrained height ratio out of (0.5x, 2.0x) at scale {scale}: {ratio:.3}x ({base_h} -> {h_s})"
            );
        }
        eprintln!("  => height ratio range: [{min_ratio:.3}x, {max_ratio:.3}x]");
    }

    // 临界折行逐像素宽度扫描（不定高）：验证极端折行边界下高度拓展倍率同样严格 < 2.0x
    eprintln!("\n=== [critical_wrap_scan] SAMPLE_LONG_MARKDOWN (w in 220..=239, 720..=739) ===");
    let scan_state = build_state(&mut ctx, SAMPLE_LONG_MARKDOWN);
    let mut max_ratio_case = (1.0_f32, 0.0_f32, 1.0_f32, 0.0_f32, 0.0_f32); // (ratio, w, scale, h1x, hs)
    let mut min_ratio_case = (1.0_f32, 0.0_f32, 1.0_f32, 0.0_f32, 0.0_f32);
    for w_int in (220..=239).chain(720..=739) {
        let w = px(w_int as f32);
        let h1x = measure_state_at(&mut ctx, &scan_state, w, 1.0)
            .height
            .as_f32();
        for &scale in &scales[1..] {
            let hs = measure_state_at(&mut ctx, &scan_state, w, scale)
                .height
                .as_f32();
            let ratio = hs / h1x;
            assert!(
                ratio > 0.5 && ratio < 2.0,
                "[critical_wrap_scan] ratio out of (0.5x, 2.0x) at w={w_int}, scale={scale}: {ratio:.3}x ({h1x} -> {hs})"
            );
            if ratio > max_ratio_case.0 {
                max_ratio_case = (ratio, w_int as f32, scale, h1x, hs);
            }
            if ratio < min_ratio_case.0 {
                min_ratio_case = (ratio, w_int as f32, scale, h1x, hs);
            }
        }
    }
    eprintln!(
        "  max expansion: {:.3}x ({:+.2}px) at w={:.0}, scale={:.3} (1.0x={:.2} -> {:.2})",
        max_ratio_case.0,
        max_ratio_case.4 - max_ratio_case.3,
        max_ratio_case.1,
        max_ratio_case.2,
        max_ratio_case.3,
        max_ratio_case.4
    );
    eprintln!(
        "  min ratio:     {:.3}x ({:+.2}px) at w={:.0}, scale={:.3} (1.0x={:.2} -> {:.2})",
        min_ratio_case.0,
        min_ratio_case.4 - min_ratio_case.3,
        min_ratio_case.1,
        min_ratio_case.2,
        min_ratio_case.3,
        min_ratio_case.4
    );
}
