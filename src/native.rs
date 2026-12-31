//! 原生 Windows 窗口宿主 + Direct3D 11 / DirectComposition 渲染后端。
//!
//! 取代 eframe 的 OpenGL(glow) 后端：窗口仍是同一个原生 Win32 窗口（winit 创建，
//! 带 `WS_EX_NOREDIRECTIONBITMAP`），但绘制改走 Direct3D 11 交换链 +
//! DirectComposition 视觉树，透明效果开启时交换链为预乘 alpha，
//! 可以直接透出 DWM Mica 系统背景。AMD 驱动只需加载 amdxx64.dll，
//! 不再加载 OpenGL ICD（atio6axx.dll / amdxc64.dll 约 220MB 映射 + 300MB 私有内存）。
//!
//! 界面布局/交互代码仍复用 `gui.rs` 里的 egui 代码：`egui-winit` 负责输入与
//! 剪贴板/IME，`egui::Context::tessellate` 生成三角网格，本模块把网格提交给
//! Direct3D 11（贴图来自 egui 字体图集与运行期图片纹理）。

use std::collections::HashMap;
use egui::ahash::HashSet;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use egui::epaint::{ClippedPrimitive, Primitive, Vertex as EguiVertex};
use egui::{Color32, TextureFilter, TextureId, TexturesDelta};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11BlendState, ID3D11Buffer, ID3D11ClassLinkage, ID3D11Device,
    ID3D11DeviceContext, ID3D11InputLayout, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_INDEX_BUFFER,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VERTEX_BUFFER,
    D3D11_BLEND_DESC, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_FILL_SOLID, D3D11_INPUT_ELEMENT_DESC, D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAP_WRITE_DISCARD,
    D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_VIEW_DESC, D3D11_SAMPLER_DESC,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_MAPPED_SUBRESOURCE,
    D3D11_VIEWPORT, D3D11_CULL_NONE, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_BLEND_ONE,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_OP_ADD, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_COMPARISON_NEVER,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R32G32_FLOAT,
    DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_CREATE_FACTORY_FLAGS, DXGI_PRESENT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{Event, WindowEvent};
use winit::event_loop::{ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use winit::window::{Window, WindowBuilder};

/// 应用与原生渲染宿主之间的接口（由 `gui::App` 实现）。
pub trait NativeApp {
    fn update(&mut self, ctx: &egui::Context);
    fn clear_color(&self) -> [f32; 4];
    fn on_exit(&mut self) {}
}

pub struct Options {
    pub title: String,
    pub initial_size: (f64, f64),
    pub min_size: Option<(f64, f64)>,
    pub icon: Option<egui::IconData>,
}

enum UserEvent {
    Wake,
    /// 从托盘/第二个实例恢复主窗口：必须在事件循环线程里走 winit API，
    /// 否则 winit 内部的 VISIBLE 标志不会同步，后续最大化/最小化命令会把窗口重新隐藏。
    Restore,
}

static RESTORE_PROXY: OnceLock<Mutex<Option<EventLoopProxy<UserEvent>>>> = OnceLock::new();

/// 请求事件循环恢复并激活主窗口（线程安全，可从托盘监听线程调用）。
pub fn request_restore() {
    if let Some(lock) = RESTORE_PROXY.get() {
        if let Ok(guard) = lock.lock() {
            if let Some(proxy) = guard.as_ref() {
                let _ = proxy.send_event(UserEvent::Restore);
            }
        }
    }
}

/// 启动原生窗口事件循环。`init` 在窗口/渲染器创建完成后调用。
pub fn run<A: NativeApp + 'static>(
    options: Options,
    init: impl FnOnce(&egui::Context, isize) -> A + 'static,
) -> Result<(), String> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| format!("创建事件循环失败: {e}"))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy: EventLoopProxy<UserEvent> = event_loop.create_proxy();
    if let Some(lock) = RESTORE_PROXY.get() {
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(proxy.clone());
        }
    } else {
        let lock = RESTORE_PROXY.get_or_init(|| Mutex::new(None));
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(proxy.clone());
        }
    }

    let ctx = egui::Context::default();
    ctx.set_request_repaint_callback(move |_info| {
        let _ = proxy.send_event(UserEvent::Wake);
    });

    let window = build_window(&options, &event_loop)?;
    center_window(&window);
    let hwnd = match window.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(w)) => w.hwnd.get() as isize,
        _ => return Err("无法获取 Win32 窗口句柄".into()),
    };

    let size = window.inner_size();
    let renderer = Renderer::new(hwnd, size.width.max(1), size.height.max(1))?;
    let state = egui_winit::State::new(
        ctx.clone(),
        egui::ViewportId::ROOT,
        &window,
        Some(window.scale_factor() as f32),
        Some(8192),
    );
    let mut viewport_info = egui::ViewportInfo::default();
    viewport_info.maximized = Some(window.is_maximized());
    viewport_info.minimized = Some(window.is_minimized().unwrap_or(false));
    viewport_info.focused = Some(window.has_focus());
    viewport_info.native_pixels_per_point = Some(window.scale_factor() as f32);

    let app = init(&ctx, hwnd);
    let mut host = Host {
        ctx,
        window,
        state,
        renderer,
        app,
        viewport_info,
        actions_requested: Default::default(),
        next_repaint: Instant::now(),
        visible: true,
    };
    host.window.request_redraw();

    event_loop
        .run(move |event, elwt| {
            let keep_running = host.handle_event(event, elwt);
            if !keep_running {
                host.app.on_exit();
                elwt.exit();
            }
        })
        .map_err(|e| format!("窗口事件循环异常: {e}"))
}

fn build_window(
    options: &Options,
    event_loop: &EventLoop<UserEvent>,
) -> Result<Arc<Window>, String> {
    use winit::platform::windows::WindowBuilderExtWindows;
    let mut wb = WindowBuilder::new()
        .with_title(&options.title)
        .with_inner_size(LogicalSize::new(
            options.initial_size.0,
            options.initial_size.1,
        ))
        .with_decorations(false)
        .with_resizable(true)
        .with_no_redirection_bitmap(true)
        .with_undecorated_shadow(true);
    if let Some((w, h)) = options.min_size {
        wb = wb.with_min_inner_size(LogicalSize::new(w, h));
    }
    if let Some(icon) = &options.icon {
        if let Ok(icon) = winit::window::Icon::from_rgba(
            icon.rgba.clone(),
            icon.width as u32,
            icon.height as u32,
        ) {
            wb = wb.with_window_icon(Some(icon));
        }
    }
    let window = wb
        .build(event_loop)
        .map_err(|e| format!("创建窗口失败: {e}"))?;
    Ok(Arc::new(window))
}

fn center_window(window: &Window) {
    if let Some(monitor) = window.current_monitor() {
        let m_pos = monitor.position();
        let m_size = monitor.size();
        let outer = window.outer_size();
        if m_size.width > outer.width && m_size.height > outer.height {
            window.set_outer_position(PhysicalPosition::new(
                m_pos.x + ((m_size.width - outer.width) / 2) as i32,
                m_pos.y + ((m_size.height - outer.height) / 2) as i32,
            ));
        }
    }
}

struct Host<A: NativeApp> {
    ctx: egui::Context,
    window: Arc<Window>,
    state: egui_winit::State,
    renderer: Renderer,
    app: A,
    viewport_info: egui::ViewportInfo,
    actions_requested: HashSet<egui_winit::ActionRequested>,
    next_repaint: Instant,
    /// 最近一次通过 winit 设置/观测到的可见状态，用于发现被外部 Win32
    /// （托盘恢复、第二实例激活）直接 ShowWindow 后与 winit 内部状态不同步的情况。
    visible: bool,
}

impl<A: NativeApp> Host<A> {
    /// 返回 false 表示应退出事件循环。
    fn handle_event(
        &mut self,
        event: Event<UserEvent>,
        elwt: &EventLoopWindowTarget<UserEvent>,
    ) -> bool {
        match event {
            Event::WindowEvent { window_id, event } if window_id == self.window.id() => {
                self.window_event(event, elwt)
            }
            Event::UserEvent(UserEvent::Wake) => {
                self.window.request_redraw();
                true
            }
            Event::UserEvent(UserEvent::Restore) => {
                self.restore_window();
                true
            }
            Event::AboutToWait => {
                self.sync_visibility_from_os();
                if Instant::now() >= self.next_repaint {
                    self.window.request_redraw();
                    self.next_repaint = Instant::now() + Duration::from_millis(500);
                }
                true
            }
            _ => true,
        }
    }

    /// 从托盘恢复窗口：统一在事件循环线程用 winit API 显示并激活，
    /// 保证 winit 的 VISIBLE 标志与真实窗口状态一致。
    fn restore_window(&mut self) {
        self.window.set_visible(true);
        if self.window.is_minimized().unwrap_or(false) {
            self.window.set_minimized(false);
        }
        self.visible = true;
        self.viewport_info.minimized = Some(self.window.is_minimized().unwrap_or(false));
        self.viewport_info.maximized = Some(self.window.is_maximized());
        self.window.focus_window();
        self.window.request_redraw();
    }

    /// 若外部代码绕过 winit 直接 ShowWindow 显示了窗口，这里补调
    /// `set_visible(true)` 让 winit 内部 VISIBLE 标志同步，避免之后
    /// 最大化/最小化/拖动命令的 apply_diff 又把窗口隐藏掉。
    fn sync_visibility_from_os(&mut self) {
        let os_visible = self.window.is_visible().unwrap_or(true);
        if os_visible && !self.visible {
            self.window.set_visible(true);
            self.visible = true;
            self.viewport_info.minimized = Some(self.window.is_minimized().unwrap_or(false));
            self.viewport_info.maximized = Some(self.window.is_maximized());
            self.window.request_redraw();
        }
    }

    fn window_event(
        &mut self,
        event: WindowEvent,
        elwt: &EventLoopWindowTarget<UserEvent>,
    ) -> bool {
        self.sync_visibility_from_os();
        let response = self.state.on_window_event(&self.window, &event);
        if response.repaint {
            self.window.request_redraw();
        }
        match &event {
            WindowEvent::CloseRequested => {
                self.viewport_info.events.push(egui::ViewportEvent::Close);
                self.ctx.request_repaint();
            }
            WindowEvent::Resized(size) => {
                if let Err(e) = self.renderer.resize(size.width.max(1), size.height.max(1)) {
                    crate::log::error(&format!("D3D11 resize 失败: {e}"));
                }
                self.viewport_info.maximized = Some(self.window.is_maximized());
                self.viewport_info.minimized = Some(self.window.is_minimized().unwrap_or(false));
                self.window.request_redraw();
            }
            WindowEvent::Focused(focused) => {
                self.viewport_info.focused = Some(*focused);
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.viewport_info.native_pixels_per_point =
                    Some(self.window.scale_factor() as f32);
                let size = self.window.inner_size();
                let _ = self.renderer.resize(size.width.max(1), size.height.max(1));
                self.window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                return self.redraw(elwt);
            }
            _ => {}
        }
        true
    }

    fn redraw(&mut self, elwt: &EventLoopWindowTarget<UserEvent>) -> bool {
        self.sync_visibility_from_os();
        let window = self.window.clone();
        let raw_input = self.state.take_egui_input(&window);

        // 把挂起中的视口事件（关闭请求等）注入本帧 RawInput；
        // 同时同步窗口当前的聚焦/最大化/最小化状态。
        let mut vp_info = self.viewport_info.clone();
        vp_info.focused = Some(window.has_focus());
        vp_info.maximized = Some(window.is_maximized());
        vp_info.minimized = Some(window.is_minimized().unwrap_or(false));
        let close_requested = vp_info.close_requested();
        let mut raw_input = raw_input;
        raw_input
            .viewports
            .insert(egui::ViewportId::ROOT, vp_info);
        self.viewport_info.events.clear();

        let app = &mut self.app;
        let full_output = self.ctx.run(raw_input, |ctx| app.update(ctx));
        let clear_color = app.clear_color();

        let mut commands = full_output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|o| o.commands.clone())
            .unwrap_or_default();
        let repaint_delay = full_output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|o| o.repaint_delay)
            .unwrap_or(Duration::from_secs(1));

        // 关闭请求：除非 App 发回了 CancelClose（例如最小化到托盘），否则退出。
        let canceled = commands.contains(&egui::ViewportCommand::CancelClose);
        if close_requested && !canceled {
            return false;
        }
        let had_commands = !commands.is_empty();

        egui_winit::process_viewport_commands(
            &self.ctx,
            &mut self.viewport_info,
            commands.drain(..),
            &window,
            &mut self.actions_requested,
        );
        // 同步 winit 实际可见状态（Visible(false) 隐藏后，下次恢复必须走 winit）
        self.visible = window.is_visible().unwrap_or(false);

        // 处理复制/粘贴/剪切等平台动作请求
        let actions: Vec<_> = self.actions_requested.drain().collect();
        for action in actions {
            match action {
                egui_winit::ActionRequested::Copy => {
                    self.state.egui_input_mut().events.push(egui::Event::Copy);
                }
                egui_winit::ActionRequested::Cut => {
                    self.state.egui_input_mut().events.push(egui::Event::Cut);
                }
                egui_winit::ActionRequested::Paste => {
                    if let Some(contents) = self.state.clipboard_text() {
                        let contents = contents.replace("\r\n", "\n");
                        if !contents.is_empty() {
                            self.state
                                .egui_input_mut()
                                .events
                                .push(egui::Event::Paste(contents));
                        }
                    }
                }
                _ => {}
            }
        }

        // 交给 egui-winit 处理光标、剪贴板、打开链接等平台输出
        self.state
            .handle_platform_output(&window, full_output.platform_output);

        let ppp = full_output.pixels_per_point;
        let primitives = self.ctx.tessellate(full_output.shapes, ppp);
        if let Err(err) = self.renderer.paint(
            &window,
            clear_color,
            full_output.textures_delta,
            &primitives,
            ppp,
        ) {
            crate::log::error(&format!("D3D11 绘制失败: {err}"));
        }

        let delay = if had_commands {
            Duration::ZERO
        } else {
            repaint_delay
        };
        self.next_repaint = Instant::now() + delay;
        elwt.set_control_flow(ControlFlow::WaitUntil(self.next_repaint));
        if delay.is_zero() {
            window.request_redraw();
        }
        true
    }
}// ==================== Direct3D 11 渲染器 ====================

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    pos: [f32; 2],
    uv: [f32; 2],
    color: [f32; 4],
}

const VS_SRC: &str = r#"
cbuffer CB : register(b0) { float2 screen_size; };
struct VSIn { float2 pos : POSITION; float2 uv : TEXCOORD0; float4 color : COLOR0; };
struct PSIn { float4 pos : SV_POSITION; float2 uv : TEXCOORD0; float4 color : COLOR0; };
PSIn VSMain(VSIn i) {
    PSIn o;
    o.pos = float4(2.0 * i.pos.x / screen_size.x - 1.0,
                   1.0 - 2.0 * i.pos.y / screen_size.y, 0.0, 1.0);
    o.uv = i.uv;
    o.color = i.color;
    return o;
}
"#;

const PS_SRC: &str = r#"
Texture2D tex : register(t0);
SamplerState samp : register(s0);
struct PSIn { float4 pos : SV_POSITION; float2 uv : TEXCOORD0; float4 color : COLOR0; };
float4 PSMain(PSIn i) : SV_TARGET {
    return tex.Sample(samp, i.uv) * i.color;
}
"#;

struct GpuTexture {
    texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    linear: bool,
}

struct DrawCmd {
    index_start: u32,
    index_count: u32,
    texture: TextureId,
    clip: egui::Rect,
    linear: bool,
}

struct Renderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    _dcomp: IDCompositionDevice,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
    rtv: Option<ID3D11RenderTargetView>,
    width: u32,
    height: u32,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    cb: ID3D11Buffer,
    vb: ID3D11Buffer,
    ib: ID3D11Buffer,
    vb_cap: usize,
    ib_cap: usize,
    linear_sampler: ID3D11SamplerState,
    point_sampler: ID3D11SamplerState,
    textures: HashMap<TextureId, GpuTexture>,
}

impl Renderer {
    fn new(hwnd: isize, width: u32, height: u32) -> Result<Self, String> {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_0]),
                windows::Win32::Graphics::Direct3D11::D3D11_SDK_VERSION,
                Some(&mut device as *mut _),
                None,
                Some(&mut context as *mut _),
            )
            .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
            let device = device.ok_or("D3D11 设备为空")?;
            let context = context.ok_or("D3D11 上下文为空")?;

            let dxgi_device: IDXGIDevice = device
                .cast()
                .map_err(|e| format!("IDXGIDevice: {e}"))?;
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))
                .map_err(|e| format!("CreateDXGIFactory2: {e}"))?;

            let mut desc = DXGI_SWAP_CHAIN_DESC1::default();
            desc.Width = width;
            desc.Height = height;
            desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            desc.SampleDesc = DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            };
            desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
            desc.BufferCount = 2;
            desc.Scaling = DXGI_SCALING_STRETCH;
            desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
            desc.AlphaMode = DXGI_ALPHA_MODE_PREMULTIPLIED;
            let swap_chain: IDXGISwapChain1 = factory
                .CreateSwapChainForComposition(&device, &desc, None)
                .map_err(|e| format!("CreateSwapChainForComposition: {e}"))?;

            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)
                .map_err(|e| format!("DCompositionCreateDevice: {e}"))?;
            let target = dcomp
                .CreateTargetForHwnd(HWND(hwnd as *mut c_void), true)
                .map_err(|e| format!("CreateTargetForHwnd: {e}"))?;
            let visual = dcomp
                .CreateVisual()
                .map_err(|e| format!("CreateVisual: {e}"))?;
            visual
                .SetContent(&swap_chain)
                .map_err(|e| format!("SetContent: {e}"))?;
            target
                .SetRoot(&visual)
                .map_err(|e| format!("SetRoot: {e}"))?;
            dcomp.Commit().map_err(|e| format!("DComp Commit: {e}"))?;

            let rtv = create_rtv(&device, &swap_chain)?;

            let vs_bytes = compile_shader(VS_SRC, "VSMain", "vs_5_0")?;
            let ps_bytes = compile_shader(PS_SRC, "PSMain", "ps_5_0")?;
            let mut vs: Option<ID3D11VertexShader> = None;
            device
                .CreateVertexShader(
                    &vs_bytes,
                    None::<&ID3D11ClassLinkage>,
                    Some(&mut vs as *mut _),
                )
                .map_err(|e| format!("CreateVertexShader: {e}"))?;
            let mut ps: Option<ID3D11PixelShader> = None;
            device
                .CreatePixelShader(&ps_bytes, None::<&ID3D11ClassLinkage>, Some(&mut ps as *mut _))
                .map_err(|e| format!("CreatePixelShader: {e}"))?;
            let vs = vs.ok_or("VS 为空")?;
            let ps = ps.ok_or("PS 为空")?;

            let elems = [
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR::from_raw(b"POSITION\0".as_ptr()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 0,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR::from_raw(b"TEXCOORD\0".as_ptr()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R32G32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 8,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR::from_raw(b"COLOR\0".as_ptr()),
                    SemanticIndex: 0,
                    Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                    InputSlot: 0,
                    AlignedByteOffset: 16,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                },
            ];
            let mut layout: Option<ID3D11InputLayout> = None;
            device
                .CreateInputLayout(&elems, &vs_bytes, Some(&mut layout as *mut _))
                .map_err(|e| format!("CreateInputLayout: {e}"))?;
            let layout = layout.ok_or("InputLayout 为空")?;

            // 预乘 alpha 混合：src + dst*(1-srcA)
            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0].BlendEnable = true.into();
            bd.RenderTarget[0].SrcBlend = D3D11_BLEND_ONE;
            bd.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
            bd.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
            bd.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
            bd.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
            bd.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
            bd.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
            let mut blend: Option<ID3D11BlendState> = None;
            device
                .CreateBlendState(&bd, Some(&mut blend as *mut _))
                .map_err(|e| format!("CreateBlendState: {e}"))?;
            let blend = blend.ok_or("BlendState 为空")?;

            let mut rd = D3D11_RASTERIZER_DESC::default();
            rd.FillMode = D3D11_FILL_SOLID;
            rd.CullMode = D3D11_CULL_NONE;
            rd.ScissorEnable = true.into();
            rd.DepthClipEnable = true.into();
            let mut raster: Option<ID3D11RasterizerState> = None;
            device
                .CreateRasterizerState(&rd, Some(&mut raster as *mut _))
                .map_err(|e| format!("CreateRasterizerState: {e}"))?;
            let raster = raster.ok_or("RasterizerState 为空")?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cb: Option<ID3D11Buffer> = None;
            device
                .CreateBuffer(&cb_desc, None, Some(&mut cb as *mut _))
                .map_err(|e| format!("CreateBuffer(cb): {e}"))?;
            let cb = cb.ok_or("CB 为空")?;

            let vb = create_dynamic_buffer(
                &device,
                4096 * std::mem::size_of::<Vertex>(),
                D3D11_BIND_VERTEX_BUFFER,
            )?;
            let ib = create_dynamic_buffer(&device, 4096 * 4, D3D11_BIND_INDEX_BUFFER)?;

            let linear_sampler = create_sampler(&device, D3D11_FILTER_MIN_MAG_MIP_LINEAR)?;
            let point_sampler = create_sampler(&device, D3D11_FILTER_MIN_MAG_MIP_POINT)?;

            Ok(Self {
                device,
                context,
                swap_chain,
                _dcomp: dcomp,
                _target: target,
                _visual: visual,
                rtv: Some(rtv),
                width,
                height,
                vs,
                ps,
                layout,
                blend,
                raster,
                cb,
                vb,
                ib,
                vb_cap: 4096,
                ib_cap: 4096,
                linear_sampler,
                point_sampler,
                textures: HashMap::new(),
            })
        }
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<(), String> {
        if width == 0 || height == 0 || (width == self.width && height == self.height) {
            return Ok(());
        }
        unsafe {
            self.context.OMSetRenderTargets(None, None);
            self.rtv = None;
            self.swap_chain
                .ResizeBuffers(
                    2,
                    width,
                    height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(0),
                )
                .map_err(|e| format!("ResizeBuffers: {e}"))?;
            self.rtv = Some(create_rtv(&self.device, &self.swap_chain)?);
            self.width = width;
            self.height = height;
        }
        Ok(())
    }

    fn paint(
        &mut self,
        _window: &Window,
        clear_color: [f32; 4],
        textures_delta: TexturesDelta,
        primitives: &[ClippedPrimitive],
        pixels_per_point: f32,
    ) -> Result<(), String> {
        unsafe {
            // ---- 1. 应用纹理变更 ----
            for (id, delta) in &textures_delta.set {
                self.apply_texture_delta(*id, delta)?;
            }

            let w = self.width as f32;
            let h = self.height as f32;

            // ---- 2. 合并所有网格的顶点/索引 ----
            let mut vertices: Vec<Vertex> = Vec::new();
            let mut indices: Vec<u32> = Vec::new();
            let mut cmds: Vec<DrawCmd> = Vec::new();
            for cp in primitives {
                let Primitive::Mesh(mesh) = &cp.primitive else {
                    continue;
                };
                if mesh.indices.is_empty() || mesh.vertices.is_empty() {
                    continue;
                }
                let Some(tex) = self.textures.get(&mesh.texture_id) else {
                    continue;
                };
                let base = vertices.len() as u32;
                vertices.reserve(mesh.vertices.len());
                for v in &mesh.vertices {
                    vertices.push(convert_vertex(v));
                }
                let start = indices.len() as u32;
                indices.reserve(mesh.indices.len());
                for &i in &mesh.indices {
                    indices.push(base + i);
                }
                cmds.push(DrawCmd {
                    index_start: start,
                    index_count: mesh.indices.len() as u32,
                    texture: mesh.texture_id,
                    clip: cp.clip_rect,
                    linear: tex.linear,
                });
            }

            let rtv = self.rtv.clone().ok_or("RTV 为空")?;
            // ---- 3. 更新动态缓冲区 ----
            if vertices.is_empty() {
                self.context.ClearRenderTargetView(&rtv, &clear_color);
            } else {
                self.ensure_buffers(vertices.len(), indices.len())?;
                upload_buffer(&self.context, &self.vb, as_bytes(&vertices));
                upload_buffer(&self.context, &self.ib, as_bytes(&indices));

                // 常量缓冲：屏幕尺寸（像素）
                let mut mapped: D3D11_MAPPED_SUBRESOURCE = Default::default();
                self.context
                    .Map(
                        &self.cb,
                        0,
                        D3D11_MAP_WRITE_DISCARD,
                        0,
                        Some(&mut mapped as *mut _),
                    )
                    .map_err(|e| format!("Map(cb): {e}"))?;
                let data = mapped.pData as *mut f32;
                *data = w / pixels_per_point;
                *data.add(1) = h / pixels_per_point;
                self.context.Unmap(&self.cb, 0);

                // ---- 4. 绑定管线状态 ----
                self.context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                self.context.ClearRenderTargetView(&rtv, &clear_color);
                self.context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: w,
                    Height: h,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]));
                self.context.RSSetState(&self.raster);
                self.context.IASetInputLayout(&self.layout);
                self.context
                    .IASetPrimitiveTopology(windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

                let stride = std::mem::size_of::<Vertex>() as u32;
                let offset = 0u32;
                let vb_opt = Some(self.vb.clone());
                self.context.IASetVertexBuffers(
                    0,
                    1,
                    Some(&vb_opt as *const _),
                    Some(&stride as *const _),
                    Some(&offset as *const _),
                );
                self.context
                    .IASetIndexBuffer(&self.ib, windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT, 0);

                self.context.VSSetShader(&self.vs, None);
                self.context.PSSetShader(&self.ps, None);
                self.context.VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
                self.context.OMSetBlendState(&self.blend, None, 0xFFFF_FFFF);

                // ---- 5. 逐网格设置裁剪并提交 ----
                for cmd in &cmds {
                    let l = (cmd.clip.min.x * pixels_per_point).floor().max(0.0) as i32;
                    let t = (cmd.clip.min.y * pixels_per_point).floor().max(0.0) as i32;
                    let r = (cmd.clip.max.x * pixels_per_point)
                        .ceil()
                        .min(self.width as f32) as i32;
                    let b = (cmd.clip.max.y * pixels_per_point)
                        .ceil()
                        .min(self.height as f32) as i32;
                    if r <= l || b <= t {
                        continue;
                    }
                    let rect = RECT {
                        left: l,
                        top: t,
                        right: r,
                        bottom: b,
                    };
                    self.context.RSSetScissorRects(Some(&[rect]));
                    let Some(tex) = self.textures.get(&cmd.texture) else {
                        continue;
                    };
                    let srv = Some(tex.srv.clone());
                    self.context.PSSetShaderResources(0, Some(&[srv]));
                    let sampler = Some(if cmd.linear {
                        self.linear_sampler.clone()
                    } else {
                        self.point_sampler.clone()
                    });
                    self.context.PSSetSamplers(0, Some(&[sampler]));
                    self.context
                        .DrawIndexed(cmd.index_count, cmd.index_start, 0);
                }
            }

            // ---- 6. 呈现 ----
            self.swap_chain
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .map_err(|e| format!("Present: {e}"))?;

            // ---- 7. 释放已删除纹理 ----
            for id in &textures_delta.free {
                self.textures.remove(id);
            }
        }
        Ok(())
    }

    fn ensure_buffers(&mut self, v_count: usize, i_count: usize) -> Result<(), String> {
        {
            if v_count > self.vb_cap {
                let cap = (v_count.next_power_of_two()).max(4096);
                self.vb = create_dynamic_buffer(
                    &self.device,
                    cap * std::mem::size_of::<Vertex>(),
                    D3D11_BIND_VERTEX_BUFFER,
                )?;
                self.vb_cap = cap;
            }
            if i_count > self.ib_cap {
                let cap = (i_count.next_power_of_two()).max(4096);
                self.ib = create_dynamic_buffer(&self.device, cap * 4, D3D11_BIND_INDEX_BUFFER)?;
                self.ib_cap = cap;
            }
        }
        Ok(())
    }

    fn apply_texture_delta(
        &mut self,
        id: TextureId,
        delta: &egui::epaint::ImageDelta,
    ) -> Result<(), String> {
        let linear = delta.options.magnification == TextureFilter::Linear;
        let [w, h] = delta.image.size();
        // 转成紧致的 RGBA8（egui Color32 已是预乘 alpha）
        let mut rgba: Vec<u8> = Vec::with_capacity(w * h * 4);
        match &delta.image {
            egui::ImageData::Color(img) => {
                for px in &img.pixels {
                    rgba.extend_from_slice(&px.to_array());
                }
            }
            egui::ImageData::Font(img) => {
                for px in img.srgba_pixels(None) {
                    rgba.extend_from_slice(&px.to_array());
                }
            }
        }
        unsafe {
            if let Some(pos) = delta.pos {
                if let Some(tex) = self.textures.get_mut(&id) {
                    let box_ = windows::Win32::Graphics::Direct3D11::D3D11_BOX {
                        left: pos[0] as u32,
                        top: pos[1] as u32,
                        front: 0,
                        right: (pos[0] + w) as u32,
                        bottom: (pos[1] + h) as u32,
                        back: 1,
                    };
                    self.context.UpdateSubresource(
                        &tex.texture,
                        0,
                        Some(&box_ as *const _),
                        rgba.as_ptr() as *const c_void,
                        (w * 4) as u32,
                        0,
                    );
                    tex.linear = linear;
                    return Ok(());
                }
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w as u32,
                Height: h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: rgba.as_ptr() as *const c_void,
                SysMemPitch: (w * 4) as u32,
                SysMemSlicePitch: 0,
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            self.device
                .CreateTexture2D(&desc, Some(&init as *const _), Some(&mut texture as *mut _))
                .map_err(|e| format!("CreateTexture2D: {e}"))?;
            let texture = texture.ok_or("纹理为空")?;
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut srv as *mut _))
                .map_err(|e| format!("CreateShaderResourceView: {e}"))?;
            let srv = srv.ok_or("SRV 为空")?;
            self.textures.insert(
                id,
                GpuTexture {
                    texture,
                    srv,
                    linear,
                },
            );
        }
        Ok(())
    }
}

fn convert_vertex(v: &EguiVertex) -> Vertex {
    let c: Color32 = v.color;
    Vertex {
        pos: [v.pos.x, v.pos.y],
        uv: [v.uv.x, v.uv.y],
        color: [
            c.r() as f32 / 255.0,
            c.g() as f32 / 255.0,
            c.b() as f32 / 255.0,
            c.a() as f32 / 255.0,
        ],
    }
}

fn as_bytes<T>(slice: &[T]) -> &[u8] {
    unsafe {
        std::slice::from_raw_parts(slice.as_ptr() as *const u8, std::mem::size_of_val(slice))
    }
}

fn create_rtv(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain1,
) -> Result<ID3D11RenderTargetView, String> {
    unsafe {
        let back_buffer: ID3D11Texture2D = swap_chain
            .GetBuffer(0)
            .map_err(|e| format!("GetBuffer: {e}"))?;
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        device
            .CreateRenderTargetView(
                &back_buffer,
                None::<*const D3D11_RENDER_TARGET_VIEW_DESC>,
                Some(&mut rtv as *mut _),
            )
            .map_err(|e| format!("CreateRenderTargetView: {e}"))?;
        rtv.ok_or_else(|| "RTV 为空".into())
    }
}

fn compile_shader(src: &str, entry: &str, target: &str) -> Result<Vec<u8>, String> {
    unsafe {
        let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        let mut err: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        let mut entry_z = entry.as_bytes().to_vec();
        entry_z.push(0);
        let mut target_z = target.as_bytes().to_vec();
        target_z.push(0);
        let hr = D3DCompile(
            src.as_ptr() as *const c_void,
            src.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR::from_raw(entry_z.as_ptr()),
            PCSTR::from_raw(target_z.as_ptr()),
            0,
            0,
            &mut blob,
            Some(&mut err as *mut _),
        );
        if let Err(e) = hr {
            let msg = err
                .map(|b| {
                    let ptr = b.GetBufferPointer() as *const u8;
                    let len = b.GetBufferSize();
                    String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
                })
                .unwrap_or_default();
            return Err(format!("D3DCompile({entry}): {e}: {msg}"));
        }
        let blob = blob.ok_or("着色器字节码为空")?;
        let ptr = blob.GetBufferPointer() as *const u8;
        let len = blob.GetBufferSize();
        Ok(std::slice::from_raw_parts(ptr, len).to_vec())
    }
}

fn create_dynamic_buffer(
    device: &ID3D11Device,
    byte_width: usize,
    bind: windows::Win32::Graphics::Direct3D11::D3D11_BIND_FLAG,
) -> Result<ID3D11Buffer, String> {
    unsafe {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: byte_width.max(16) as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut buf: Option<ID3D11Buffer> = None;
        device
            .CreateBuffer(&desc, None, Some(&mut buf as *mut _))
            .map_err(|e| format!("CreateBuffer: {e}"))?;
        buf.ok_or_else(|| "缓冲区为空".into())
    }
}

fn upload_buffer(context: &ID3D11DeviceContext, buf: &ID3D11Buffer, data: &[u8]) {
    unsafe {
        let mut mapped: D3D11_MAPPED_SUBRESOURCE = Default::default();
        if context
            .Map(
                buf,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                Some(&mut mapped as *mut _),
            )
            .is_ok()
        {
            std::ptr::copy_nonoverlapping(data.as_ptr(), mapped.pData as *mut u8, data.len());
            context.Unmap(buf, 0);
        }
    }
}

fn create_sampler(
    device: &ID3D11Device,
    filter: windows::Win32::Graphics::Direct3D11::D3D11_FILTER,
) -> Result<ID3D11SamplerState, String> {
    unsafe {
        let desc = D3D11_SAMPLER_DESC {
            Filter: filter,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        let mut sampler: Option<ID3D11SamplerState> = None;
        device
            .CreateSamplerState(&desc, Some(&mut sampler as *mut _))
            .map_err(|e| format!("CreateSamplerState: {e}"))?;
        sampler.ok_or_else(|| "采样器为空".into())
    }
}












