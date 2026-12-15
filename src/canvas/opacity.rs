use gpui_kit::{
    AnyElement, App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement,
    LayoutId, Pixels, Style, Window, relative,
};

/// 在 paint 阶段用 [`Window::with_opacity_paint`] 后处理子树透明度，
/// 不改动 `element_opacity`，从而让内部 `.cached(...)` 视图持续命中缓存。
pub struct OpacityPaint {
    opacity: f32,
    style: Style,
    child: AnyElement,
}

impl OpacityPaint {
    pub fn new(opacity: f32, child: impl IntoElement) -> Self {
        Self {
            opacity: opacity.clamp(0.0, 1.0),
            style: Style::default(),
            child: child.into_any_element(),
        }
    }

    pub fn w_full(mut self) -> Self {
        self.style.size.width = relative(1.).into();
        self
    }

    pub fn size_full(mut self) -> Self {
        self.style.size.width = relative(1.).into();
        self.style.size.height = relative(1.).into();
        self
    }
}

impl IntoElement for OpacityPaint {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for OpacityPaint {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let child_id = self.child.request_layout(window, cx);
        let layout_id = window.request_layout(self.style.clone(), [child_id], cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_opacity_paint(self.opacity, |window| {
            self.child.paint(window, cx);
        });
    }
}
