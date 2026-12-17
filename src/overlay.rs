//! 画面下部のフローティングバー。
//!
//! 待機時は細い半透明ライン、録音・推論時は小さなピルへ滑らかに展開する。
//! ライブプレビュー中はそのピル自体を横へ広げ、左端の波形と本文を 1 つの
//! 半透明カプセルに収める。Win32 のレイヤードウィンドウに tiny-skia で
//! 描画するため、フォーカスを奪わず、クリックも透過する。

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Wrap,
};
use tao::event_loop::EventLoopProxy;
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, Path, PathBuilder,
    Pixmap, Rect, Shader, SpreadMode, Stroke, Transform,
};
use windows_sys::Win32::Foundation::{GetLastError, HWND, POINT, RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP,
    HDC, HGDIOBJ, ReleaseDC, ScreenToClient, SelectObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetWindowLongPtrW, HTCLIENT,
    HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, IDC_HAND, KillTimer, LoadCursorW, MA_NOACTIVATE,
    RegisterClassW, SPI_GETWORKAREA, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetCursor, SetTimer,
    SetWindowLongPtrW, SetWindowPos, SystemParametersInfoW, ULW_ALPHA, UpdateLayeredWindow,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCHITTEST, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::preview::PreviewSnapshot;
use crate::state::VisualState;
use crate::ui::UiEvent;
use crate::win::wide;

/// `Win32_UI_Controls` を追加せずに使うための定数。
const WM_MOUSELEAVE: u32 = 0x02A3;

const CLASS_NAME: &str = "BAREVoiceJPOverlay";
const TIMER_ID: usize = 1;
/// 録音・推論・アニメーション中の更新間隔。
const ACTIVE_TIMER_MS: u32 = 16;
/// 待機中に変化を確認する間隔。
const IDLE_TIMER_MS: u32 = 50;
/// 非表示かつ無効時の確認間隔。
const HIDDEN_TIMER_MS: u32 = 250;
/// 影を含めたウィンドウの論理サイズ。
const WINDOW_WIDTH: f32 = 170.0;
const WINDOW_HEIGHT: f32 = 56.0;
/// 待機時の短いライン。
const IDLE_WIDTH: f32 = 48.0;
const IDLE_HEIGHT: f32 = 5.0;
/// 待機ラインにホバーした時のサイズ。
const IDLE_HOVER_WIDTH: f32 = 65.0;
const IDLE_HOVER_HEIGHT: f32 = 8.0;
/// 録音・推論時の極小ピル。
const ACTIVE_WIDTH: f32 = 130.0;
const ACTIVE_HEIGHT: f32 = 28.0;
/// ピル内に高密度で並べるバー本数。
const BAR_COUNT: usize = 24;
/// バー間の目標ギャップ (論理 px)。
const BAR_GAP: f32 = 2.25;
/// ピル左右の波形余白 (論理 px)。丸いカーブの内側に収める。
const BAR_SIDE_PAD: f32 = 12.0;
/// バーの最大高さ (論理 px)。
const BAR_MAX_HEIGHT: f32 = 20.5;

/// プレビュー表示時のウィンドウ幅 (論理 px)。
const PREVIEW_WIDTH: f32 = 460.0;
/// カプセル左右のウィンドウ余白 (影と閉じるボタンを含む)。
const PREVIEW_SIDE_MARGIN: f32 = 18.0;
/// カプセル上端のウィンドウ余白 (影を含む)。
const PREVIEW_TOP_MARGIN: f32 = 8.0;
/// カプセル下端とウィンドウ下端の余白。
const PREVIEW_BOTTOM_MARGIN: f32 = 10.0;
/// カプセル内の上下パディング。
const PREVIEW_PADDING_Y: f32 = 7.0;
/// 左端の波形エリアの左余白。
const PREVIEW_WAVE_PAD_LEFT: f32 = 11.0;
/// 波形エリアの幅。
const PREVIEW_WAVE_WIDTH: f32 = 22.0;
/// 波形と本文の間隔。
const PREVIEW_TEXT_GAP: f32 = 8.0;
/// 本文の右余白。
const PREVIEW_PADDING_X: f32 = 12.0;
/// カプセル左端から本文の描画開始位置まで。
const PREVIEW_TEXT_LEFT: f32 = PREVIEW_WAVE_PAD_LEFT + PREVIEW_WAVE_WIDTH + PREVIEW_TEXT_GAP;
/// カプセル内の波形の最大高さ (論理 px)。
const PREVIEW_WAVE_MAX_HEIGHT: f32 = 12.0;
/// カプセル内の波形の本数。
const PREVIEW_WAVE_BARS: usize = 5;
/// 本文のフォントサイズ (論理 px)。
const PREVIEW_FONT_SIZE: f32 = 14.0;
/// 本文の行高 (論理 px)。行間を詰めて 2 行に収める。
const PREVIEW_LINE_HEIGHT: f32 = 17.0;
/// 同時に見せる最大行数。超えた分は上へ流す。
const PREVIEW_MAX_LINES: usize = 2;
/// カプセルの角丸半径。
const PREVIEW_RADIUS: f32 = 14.0;
/// プレビュー本文のフォント。Windows 10/11 標準の日本語 UI フォント。
const PREVIEW_FONT_FAMILY: &str = "Yu Gothic UI";
/// 本文の色。確定・仮を区別せず単色の白で描く。
const PREVIEW_TEXT_COLOR: TextColor = TextColor::rgb(255, 255, 255);

/// マイクレベル・表示状態・有効フラグを共有してバーを作る。
pub(crate) struct Overlay {
    hwnd: HWND,
}

impl Overlay {
    /// レイヤードウィンドウを作成し、16ms タイマーで描画を開始する。
    pub(crate) fn new(
        level: Arc<AtomicU32>,
        visual: Arc<AtomicU8>,
        enabled: Arc<AtomicBool>,
        preview: Arc<Mutex<crate::preview::PreviewSnapshot>>,
        preview_generation: Arc<AtomicU64>,
        proxy: EventLoopProxy<UiEvent>,
    ) -> Result<Self, String> {
        let class = wide(CLASS_NAME);
        let title = wide("BAREVoiceJP");
        // SAFETY: クラス名は NUL 終端で、コールバックは 'static 関数。
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let window_class = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            let atom = RegisterClassW(&window_class);
            if atom == 0 {
                let error = GetLastError();
                if error != 1410 {
                    return Err(format!(
                        "オーバーレイのウィンドウクラスを登録できません: {error}"
                    ));
                }
            }

            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return Err(format!(
                    "オーバーレイウィンドウを作成できません (error={})",
                    GetLastError()
                ));
            }

            let ctx = Box::new(Ctx::new(
                hwnd,
                level,
                visual,
                enabled,
                preview,
                preview_generation,
                proxy,
            ));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(ctx) as isize);
            SetTimer(hwnd, TIMER_ID, ACTIVE_TIMER_MS, None);
            Ok(Self { hwnd })
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        // SAFETY: この HWND は new() が作成したもの。
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}

/// 1 ティックで描画に影響する入力のスナップショット。
#[derive(Clone, Copy, Debug, PartialEq)]
struct FrameSample {
    state: VisualState,
    level: f32,
    preview_generation: u64,
    preview_lines: usize,
    window_width: f32,
    window_height: f32,
    width: f32,
    height: f32,
    alpha: f32,
    hover_t: f32,
    visible: bool,
}

fn frame_changed(before: &FrameSample, after: &FrameSample) -> bool {
    before != after
}

fn timer_interval_ms(enabled: bool, visible: bool, active: bool, settling: bool) -> u32 {
    if !enabled {
        return if visible {
            ACTIVE_TIMER_MS
        } else {
            HIDDEN_TIMER_MS
        };
    }
    if active || settling || !visible {
        ACTIVE_TIMER_MS
    } else {
        IDLE_TIMER_MS
    }
}

/// オーバーレイの描画・ホバー・アニメーション状態。
struct Ctx {
    hwnd: HWND,
    level: Arc<AtomicU32>,
    visual: Arc<AtomicU8>,
    enabled: Arc<AtomicBool>,
    preview: Arc<Mutex<crate::preview::PreviewSnapshot>>,
    preview_generation: Arc<AtomicU64>,
    proxy: EventLoopProxy<UiEvent>,
    scale: f32,
    surface: Option<Surface>,
    pixmap: Option<Pixmap>,
    unit_circle: Option<Path>,
    /// プレビュー本文の整形・描画状態。初回のテキスト表示時に作る。
    text: Option<TextRenderer>,
    /// 現在表示しているプレビューの行数 (0 = テキスト無し)。
    preview_lines: usize,
    /// ウィンドウ全体の論理サイズ。プレビュー行数に応じて上へ伸びる。
    window_width: f32,
    window_height: f32,
    /// 現在の論理サイズ。待機ラインと録音ピルの間を補間する。
    width: f32,
    height: f32,
    heights: [f32; BAR_COUNT],
    visible: bool,
    hover: bool,
    hover_t: f32,
    tracking_leave: bool,
    alpha: f32,
    last_state: VisualState,
    state_since: Instant,
    seen_preview_generation: u64,
    timer_ms: u32,
    render_dirty: bool,
}

impl Ctx {
    fn new(
        hwnd: HWND,
        level: Arc<AtomicU32>,
        visual: Arc<AtomicU8>,
        enabled: Arc<AtomicBool>,
        preview: Arc<Mutex<crate::preview::PreviewSnapshot>>,
        preview_generation: Arc<AtomicU64>,
        proxy: EventLoopProxy<UiEvent>,
    ) -> Self {
        let mut ctx = Self {
            hwnd,
            level,
            visual,
            enabled,
            preview,
            preview_generation,
            proxy,
            scale: 1.0,
            surface: None,
            pixmap: None,
            unit_circle: PathBuilder::from_circle(0.0, 0.0, 1.0),
            text: None,
            preview_lines: 0,
            window_width: WINDOW_WIDTH,
            window_height: WINDOW_HEIGHT,
            width: IDLE_WIDTH,
            height: IDLE_HEIGHT,
            heights: [2.2; BAR_COUNT],
            visible: false,
            hover: false,
            hover_t: 0.0,
            tracking_leave: false,
            alpha: 0.0,
            last_state: VisualState::Idle,
            state_since: Instant::now(),
            seen_preview_generation: u64::MAX,
            timer_ms: ACTIVE_TIMER_MS,
            render_dirty: true,
        };
        ctx.reposition();
        ctx
    }

    fn set_scale(&mut self, scale: f32) {
        if (scale - self.scale).abs() < 0.01 {
            return;
        }
        self.scale = scale;
        self.surface = None;
        self.pixmap = None;
        self.render_dirty = true;
    }

    fn reposition(&mut self) {
        // SAFETY: SCALE は初期化済み。DPI が取得できなければ 96 とみなす。
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        self.set_scale(scale);

        let mut work: RECT = unsafe { std::mem::zeroed() };
        // SAFETY: 出力先は有効な RECT。
        let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0) };
        let (width, height) = pixel_size(self.window_width, self.window_height, scale);
        let (x, y) = if ok != 0 {
            (
                work.left + ((work.right - work.left) - width) / 2,
                work.bottom - height - (6.0 * scale) as i32,
            )
        } else {
            (0, 0)
        };
        // SAFETY: 作成済みウィンドウの位置とサイズを更新する。
        unsafe {
            SetWindowPos(self.hwnd, HWND_TOPMOST, x, y, width, height, SWP_NOACTIVATE);
        }
        self.render_dirty = true;
    }

    /// ウィンドウサイズが変わったとき、下端を固定したまま位置と大きさを更新する。
    fn apply_window_size(&mut self) {
        let (width, height) = pixel_size(self.window_width, self.window_height, self.scale);
        // SAFETY: 作成済みウィンドウの位置とサイズを更新する。
        unsafe {
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                self.window_x(width),
                self.window_y(height),
                width,
                height,
                SWP_NOACTIVATE,
            );
        }
    }

    /// プレビュー行数に応じたウィンドウの論理サイズ。
    fn target_window_size(&self, lines: usize) -> (f32, f32) {
        preview_window_size(lines)
    }

    /// ピル本体の物理矩形。プレビュー中は下端を固定したまま上へ伸びる。
    fn pill_rect(&self) -> Rect {
        let scale = self.scale;
        let width = (self.width * scale).max(1.0);
        let height = (self.height * scale).max(1.0);
        if self.preview_lines == 0 {
            return content_rect(self.width, self.height, scale);
        }
        Rect::from_xywh(
            (self.window_width * scale - width) * 0.5,
            self.window_height * scale - PREVIEW_BOTTOM_MARGIN * scale - height,
            width,
            height,
        )
        .unwrap_or_else(|| Rect::from_xywh(0.0, 0.0, 1.0, 1.0).expect("1x1 の有効な矩形"))
    }

    /// 共有プレビューを読み、必要なら整形し直して表示行数を返す。
    fn refresh_text(&mut self) -> usize {
        let snapshot = {
            let preview = self
                .preview
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            preview.clone()
        };
        let has_text = !snapshot.committed.is_empty() || !snapshot.tentative.is_empty();
        if !has_text {
            self.preview_lines = 0;
            return 0;
        }

        if self.text.is_none() {
            self.text = Some(TextRenderer::new(self.scale));
        }
        let width_px = preview_text_width() * self.scale;
        let Some(text) = self.text.as_mut() else {
            self.preview_lines = 0;
            return 0;
        };
        let lines = text.update(&snapshot, width_px, self.scale);
        self.preview_lines = lines.min(PREVIEW_MAX_LINES);
        self.preview_lines
    }

    /// ウィンドウサイズを目標値へ更新する。変わったら `true`。
    fn update_window_size(&mut self, lines: usize) -> bool {
        let (width, height) = self.target_window_size(lines);
        if (width - self.window_width).abs() < 0.5 && (height - self.window_height).abs() < 0.5 {
            return false;
        }
        self.window_width = width;
        self.window_height = height;
        true
    }

    fn hit_rect(&self) -> Rect {
        let rect = self.pill_rect();
        let pad_y = if self.height < 8.0 {
            4.5 * self.scale
        } else {
            2.0 * self.scale
        };
        let pad_x = 3.0 * self.scale;
        Rect::from_xywh(
            rect.left() - pad_x,
            rect.top() - pad_y,
            rect.width() + pad_x * 2.0,
            rect.height() + pad_y * 2.0,
        )
        .unwrap_or(rect)
    }

    fn is_close(&self, x: f32, y: f32) -> bool {
        let rect = self.pill_rect();
        let (cx, cy) = close_center(rect, self.scale);
        let radius = 7.0 * self.scale;
        let dx = x - cx;
        let dy = y - cy;
        dx * dx + dy * dy <= radius * radius
    }

    /// マウス位置がバー本体 (または閉じるボタン) の上か。
    fn is_hit(&self, x: f32, y: f32) -> bool {
        let hit = self.hit_rect();
        let inside_rect =
            x >= hit.left() && x <= hit.right() && y >= hit.top() && y <= hit.bottom();
        inside_rect || self.is_close(x, y)
    }

    fn on_mouse_move(&mut self, x: f32, y: f32) {
        let hit = self.is_hit(x, y);
        self.hover = hit;
        if hit && !self.tracking_leave {
            let mut track = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            // SAFETY: hwnd はこのウィンドウ。track は有効な出力先。
            unsafe {
                TrackMouseEvent(&mut track);
            }
            self.tracking_leave = true;
        }
        // SAFETY: 標準カーソルを読み込むだけ。
        unsafe {
            let cursor = if hit { IDC_HAND } else { IDC_ARROW };
            SetCursor(LoadCursorW(std::ptr::null_mut(), cursor));
        }
    }

    fn on_mouse_leave(&mut self) {
        self.hover = false;
        self.tracking_leave = false;
    }

    fn on_click(&self, x: f32, y: f32) {
        if self.is_close(x, y) {
            let _ = self.proxy.send_event(UiEvent::Quit);
        } else if self.is_hit(x, y) {
            let _ = self.proxy.send_event(UiEvent::ShowSettings);
        }
    }

    fn current_level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    fn frame_sample(
        &self,
        state: VisualState,
        level: f32,
        preview_generation: u64,
        preview_lines: usize,
    ) -> FrameSample {
        let level_visible = state != VisualState::Idle || preview_lines > 0;
        FrameSample {
            state,
            level: if level_visible { level } else { 0.0 },
            preview_generation,
            preview_lines,
            window_width: self.window_width,
            window_height: self.window_height,
            width: self.width,
            height: self.height,
            alpha: self.alpha,
            hover_t: self.hover_t,
            visible: self.visible,
        }
    }

    fn update_timer(&mut self, interval_ms: u32) {
        if self.timer_ms == interval_ms {
            return;
        }
        self.timer_ms = interval_ms;
        // SAFETY: hwnd はこのウィンドウ。同じ ID のタイマーを置き換える。
        unsafe {
            SetTimer(self.hwnd, TIMER_ID, interval_ms, None);
        }
    }

    /// 状態を補間し、描画入力が変化したときだけ描き直す。
    fn tick(&mut self) {
        let previous_state = self.last_state;
        let previous_level = self.current_level();
        let previous_generation = self.seen_preview_generation;
        let before = self.frame_sample(
            previous_state,
            previous_level,
            previous_generation,
            self.preview_lines,
        );

        let state = VisualState::from_u8(self.visual.load(Ordering::Relaxed));
        if state != self.last_state {
            self.last_state = state;
            self.state_since = Instant::now();
        }
        let enabled = self.enabled.load(Ordering::Relaxed);
        let hover_target = if enabled && self.visible && self.hover {
            1.0
        } else {
            0.0
        };
        self.hover_t += (hover_target - self.hover_t) * 0.28;
        if (hover_target - self.hover_t).abs() < 0.01 {
            self.hover_t = hover_target;
        }

        if !enabled {
            self.preview_lines = 0;
            if self.visible {
                self.alpha = (self.alpha - 0.09).max(0.0);
                if self.alpha <= 0.0 {
                    self.alpha = 0.0;
                    self.visible = false;
                    // SAFETY: 作成済みウィンドウを隠す。
                    unsafe {
                        windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(self.hwnd, SW_HIDE);
                    }
                }
            }
            let after = self.frame_sample(
                VisualState::Idle,
                self.current_level(),
                self.seen_preview_generation,
                self.preview_lines,
            );
            let dirty = self.render_dirty || frame_changed(&before, &after);
            if dirty {
                if self.visible {
                    self.render(VisualState::Idle);
                }
                self.render_dirty = false;
            }
            self.update_timer(timer_interval_ms(false, self.visible, false, false));
            return;
        }

        // プレビュー本文は世代番号が変わったときだけ読んで整形する。
        let generation = self.preview_generation.load(Ordering::Acquire);
        if generation != self.seen_preview_generation {
            self.seen_preview_generation = generation;
            self.refresh_text();
        }
        let lines = self.preview_lines;
        let resized = self.update_window_size(lines);
        if resized && self.visible {
            self.apply_window_size();
        }

        if !self.visible {
            self.reposition();
            self.visible = true;
            self.alpha = 0.0;
            // SAFETY: フォーカスを奪わず最前面に表示する。
            unsafe {
                let (width, height) = pixel_size(self.window_width, self.window_height, self.scale);
                SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    self.window_x(width),
                    self.window_y(height),
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }

        self.alpha = (self.alpha + 0.16).min(1.0);
        let active = state != VisualState::Idle;
        // プレビューが消えたら、広いカプセルが縮んだウィンドウからはみ出さない
        // よう即座に通常ピルまで戻す (残りは下の補間で滑らかに縮む)。
        if lines == 0 {
            self.width = self.width.min(ACTIVE_WIDTH);
        }
        // 待機中だけホバーで一回り膨らませ、クリック可能であることを示す。
        let idle_hover = if active { 0.0 } else { self.hover_t };
        let target_width = if lines > 0 {
            preview_capsule_width()
        } else if active {
            ACTIVE_WIDTH
        } else {
            IDLE_WIDTH + (IDLE_HOVER_WIDTH - IDLE_WIDTH) * idle_hover
        };
        let target_height = if lines > 0 {
            preview_capsule_height(lines)
        } else if active {
            ACTIVE_HEIGHT
        } else {
            IDLE_HEIGHT + (IDLE_HOVER_HEIGHT - IDLE_HEIGHT) * idle_hover
        };
        let width_speed = if target_width > self.width {
            // 本文が乗り始めたら素早く横へ広げ、文字の出遅れを抑える。
            if lines > 0 { 0.55 } else { 0.34 }
        } else {
            0.20
        };
        let height_speed = if target_height > self.height {
            0.52
        } else {
            0.26
        };
        self.width += (target_width - self.width) * width_speed;
        self.height += (target_height - self.height) * height_speed;
        if (target_width - self.width).abs() < 0.05 {
            self.width = target_width;
        }
        if (target_height - self.height).abs() < 0.05 {
            self.height = target_height;
        }

        let after = self.frame_sample(
            state,
            self.current_level(),
            self.seen_preview_generation,
            self.preview_lines,
        );
        let dirty = self.render_dirty || frame_changed(&before, &after) || active;
        if dirty {
            self.render(state);
            self.render_dirty = false;
        }
        let settling = self.alpha < 1.0
            || self.width != target_width
            || self.height != target_height
            || self.hover_t != hover_target;
        self.update_timer(timer_interval_ms(true, self.visible, active, settling));
    }

    fn window_x(&self, width: i32) -> i32 {
        let mut work: RECT = unsafe { std::mem::zeroed() };
        // SAFETY: 出力先は有効な RECT。
        let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0) };
        if ok == 0 {
            0
        } else {
            work.left + ((work.right - work.left) - width) / 2
        }
    }

    fn window_y(&self, height: i32) -> i32 {
        let mut work: RECT = unsafe { std::mem::zeroed() };
        // SAFETY: 出力先は有効な RECT。
        let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0) };
        if ok == 0 {
            0
        } else {
            work.bottom - height - (6.0 * self.scale) as i32
        }
    }

    /// 現在のサイズ・状態でピルと波形を描き、レイヤードウィンドウへ転送する。
    fn render(&mut self, state: VisualState) {
        let (width, height) = pixel_size(self.window_width, self.window_height, self.scale);
        let (width_u32, height_u32) = (width as u32, height as u32);
        if self
            .surface
            .as_ref()
            .is_none_or(|surface| surface.width != width_u32 || surface.height != height_u32)
        {
            self.surface = Surface::new(width_u32, height_u32);
            self.pixmap = Pixmap::new(width_u32, height_u32);
        }
        let scale = self.scale;
        let base_rect = self.pill_rect();
        let lift = self.hover_t * 2.2 * scale;
        let rect = Rect::from_xywh(
            base_rect.left(),
            base_rect.top() - lift,
            base_rect.width(),
            base_rect.height(),
        )
        .unwrap_or(base_rect);
        let preview_lines = self.preview_lines;
        let in_preview = preview_lines > 0;
        let gate = ((self.height - IDLE_HEIGHT) / (ACTIVE_HEIGHT - IDLE_HEIGHT)).clamp(0.0, 1.0);

        let (Some(surface), Some(pixmap)) = (self.surface.as_ref(), self.pixmap.as_mut()) else {
            crate::warn!("オーバーレイの描画面を確保できません");
            return;
        };
        pixmap.fill(Color::TRANSPARENT);

        // 柔らかいアンビエントシャドウ。待機ラインは白背景でも見えるよう濃めにする。
        let idle = (1.0 - gate).powf(1.4);
        let shadow_radius = if in_preview {
            PREVIEW_RADIUS * scale
        } else {
            rect.height() * 0.5
        };
        for (index, path) in shadow_paths(rect, scale, shadow_radius).iter().enumerate() {
            let alpha = ((2.0 + index as f32 * 1.5) * (0.28 + 0.72 * gate)
                + (5.0 + index as f32 * 2.2) * idle) as u8;
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(30, 41, 59, alpha));
            pixmap.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
        }

        if let Some(pill) = rounded_rect(
            rect,
            if in_preview {
                PREVIEW_RADIUS * scale
            } else {
                rect.height() * 0.5
            },
        ) {
            // 待機・録音・プレビューを問わず、常に同じ半透明ダーク。
            // 背後の画面が透け、白い枠だけが輪郭を締める。
            let mut fill = Paint::default();
            fill.set_color(Color::from_rgba8(16, 19, 26, 153));
            fill.anti_alias = true;
            pixmap.fill_path(&pill, &fill, FillRule::Winding, Transform::identity(), None);

            let mut edge = Paint::default();
            edge.set_color(Color::from_rgba8(255, 255, 255, 38));
            pixmap.stroke_path(
                &pill,
                &edge,
                &Stroke {
                    width: 1.0 * scale,
                    ..Stroke::default()
                },
                Transform::identity(),
                None,
            );
        }

        if in_preview {
            // 左端のコンパクトな波形だけをカプセル内に置く。
            let wave = Rect::from_xywh(
                rect.left() + PREVIEW_WAVE_PAD_LEFT * scale,
                rect.top(),
                PREVIEW_WAVE_WIDTH * scale,
                rect.height(),
            )
            .unwrap_or(rect);
            Self::render_bars(
                pixmap,
                state,
                wave,
                scale,
                gate,
                &mut self.heights,
                &self.unit_circle,
                self.state_since,
                &self.level,
                0.0,
                PREVIEW_WAVE_BARS,
                PREVIEW_WAVE_MAX_HEIGHT * scale,
            );
        } else {
            Self::render_bars(
                pixmap,
                state,
                rect,
                scale,
                gate,
                &mut self.heights,
                &self.unit_circle,
                self.state_since,
                &self.level,
                BAR_SIDE_PAD * scale,
                BAR_COUNT,
                BAR_MAX_HEIGHT * scale,
            );
        }

        // 本文は純白のみ。影は敷かない。
        if in_preview {
            let capsule_width = preview_capsule_width() * scale;
            let capsule_height = preview_capsule_height(preview_lines) * scale;
            let settled = (rect.width() - capsule_width).abs() < 1.0
                && (rect.height() - capsule_height).abs() < 1.0;
            if settled && let Some(text) = self.text.as_mut() {
                let origin_x = rect.left() + PREVIEW_TEXT_LEFT * scale;
                let origin_y = rect.top() + PREVIEW_PADDING_Y * scale;
                text.draw(pixmap, origin_x, origin_y, preview_lines);
            }
        }

        if self.hover_t > 0.04 {
            let (cx, cy) = close_center(rect, scale);
            let radius = 6.5 * scale;
            let mut circle = Paint::default();
            circle.set_color(Color::from_rgba8(
                255,
                255,
                255,
                (180.0 * self.hover_t) as u8,
            ));
            if let Some(circle_path) = PathBuilder::from_circle(cx, cy, radius) {
                pixmap.fill_path(
                    &circle_path,
                    &circle,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
                let mut edge = Paint::default();
                edge.set_color(Color::from_rgba8(
                    148,
                    163,
                    184,
                    (95.0 * self.hover_t) as u8,
                ));
                pixmap.stroke_path(
                    &circle_path,
                    &edge,
                    &Stroke {
                        width: 0.8 * scale,
                        ..Stroke::default()
                    },
                    Transform::identity(),
                    None,
                );
            }

            let mut cross = PathBuilder::new();
            let r = 2.6 * scale;
            cross.move_to(cx - r, cy - r);
            cross.line_to(cx + r, cy + r);
            cross.move_to(cx + r, cy - r);
            cross.line_to(cx - r, cy + r);
            if let Some(cross) = cross.finish() {
                let mut paint = Paint::default();
                paint.set_color(Color::from_rgba8(71, 85, 105, (215.0 * self.hover_t) as u8));
                paint.anti_alias = true;
                pixmap.stroke_path(
                    &cross,
                    &paint,
                    &Stroke {
                        width: 1.25 * scale,
                        line_cap: LineCap::Round,
                        line_join: LineJoin::Round,
                        ..Stroke::default()
                    },
                    Transform::identity(),
                    None,
                );
            }
        }

        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (self.alpha.clamp(0.0, 1.0) * 255.0) as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        surface.update(self.hwnd, pixmap, &blend);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_bars(
        pixmap: &mut Pixmap,
        state: VisualState,
        rect: Rect,
        scale: f32,
        gate: f32,
        heights: &mut [f32; BAR_COUNT],
        unit_circle: &Option<Path>,
        state_since: Instant,
        level: &AtomicU32,
        side_pad: f32,
        bar_count: usize,
        max_height: f32,
    ) {
        if gate <= 0.02 {
            return;
        }
        let bar_count = bar_count.clamp(2, BAR_COUNT);
        let heights = &mut heights[..bar_count];

        let center_y = rect.top() + rect.height() * 0.5;
        let center_x = rect.left() + rect.width() * 0.5;
        // バーをほぼ隙間なく並べる。ピルがまだ細い間は外へはみ出すため描かない。
        let available = (rect.width() - side_pad * 2.0).max(1.0);
        let target_gap = BAR_GAP * scale;
        let bar_width = ((available - target_gap * (bar_count as f32 - 1.0)) / bar_count as f32)
            .clamp(2.0 * scale, 3.0 * scale);
        let gap = (available - bar_width * bar_count as f32) / (bar_count as f32 - 1.0);
        if gap < 2.0 * scale {
            return;
        }
        let group_width = bar_count as f32 * bar_width + (bar_count as f32 - 1.0) * gap;
        let start_x = rect.left() + (rect.width() - group_width) * 0.5;
        let glow_scale = (max_height / (BAR_MAX_HEIGHT * scale)).clamp(0.3, 1.0);

        let elapsed = state_since.elapsed().as_secs_f32();
        match state {
            VisualState::Recording => {
                // RMS を強めに持ち上げ、声の立ち上がりへ俊敏に追従させる。
                let rms = f32::from_bits(level.load(Ordering::Relaxed));
                let normalized = (rms.max(0.0) * 14.0).sqrt().clamp(0.0, 1.0);
                let phase = elapsed * 7.4;
                for (index, current) in heights.iter_mut().enumerate() {
                    let x = index as f32 / (bar_count as f32 - 1.0) * 2.0 - 1.0;
                    let bell = (-2.8 * x * x).exp();
                    // 中央から左右へ流れる成分と、微小な揺らぎを重ねる。
                    let ripple = (phase - index as f32 * 0.42).sin();
                    let shimmer = noise(elapsed * 9.0 + index as f32 * 2.17);
                    let target = (2.4
                        + normalized * (4.5 + 13.5 * bell) * glow_scale
                        + ripple * 0.35 * (0.35 + 0.65 * bell)
                        + shimmer * 0.30 * (0.25 + 0.75 * bell))
                        .clamp(2.0, max_height.max(2.0));
                    let coefficient = if target > *current { 0.82 } else { 0.42 };
                    *current += (target - *current) * coefficient;
                }
            }
            VisualState::Processing | VisualState::Pasting => {
                let pulse = (elapsed * 9.0).sin() * 0.5 + 0.5;
                for height in heights.iter_mut() {
                    let target = (2.0 + pulse * 2.5).min(max_height.max(2.0));
                    *height += (target - *height) * 0.32;
                }
            }
            VisualState::Idle => {
                for height in heights.iter_mut() {
                    *height += (0.0 - *height) * 0.35;
                }
            }
        }

        let converge = match state {
            VisualState::Processing | VisualState::Pasting => (elapsed * 5.5).clamp(0.0, 1.0),
            _ => 0.0,
        };

        if converge > 0.0
            && gate > 0.1
            && let Some(circle) = unit_circle
        {
            let pulse = (elapsed * 9.0).sin() * 0.5 + 0.5;
            let mut glow = Paint::default();
            glow.set_color(Color::from_rgba8(99, 102, 241, (22.0 * gate) as u8));
            let radius = (9.0 + pulse * 4.0) * scale * gate.max(0.35) * glow_scale;
            pixmap.fill_path(
                circle,
                &glow,
                FillRule::Winding,
                Transform::from_scale(radius, radius).post_translate(center_x, center_y),
                None,
            );
            glow.set_color(Color::from_rgba8(129, 140, 248, (42.0 * gate) as u8));
            let radius = (5.0 + pulse * 2.0) * scale * gate.max(0.35) * glow_scale;
            pixmap.fill_path(
                circle,
                &glow,
                FillRule::Winding,
                Transform::from_scale(radius, radius).post_translate(center_x, center_y),
                None,
            );
        }

        let paint = Paint {
            shader: bar_shader(start_x, start_x + group_width),
            anti_alias: true,
            ..Paint::default()
        };
        let glow = Paint {
            shader: glow_shader(start_x, start_x + group_width),
            ..Paint::default()
        };

        for (index, height) in heights.iter().enumerate() {
            let original_x = start_x + index as f32 * (bar_width + gap);
            let x = original_x + (center_x - original_x) * converge;
            let height = (*height * gate).clamp(0.0, max_height);
            if height < 1.0 * scale {
                continue;
            }
            let top = center_y - height * 0.5;
            if let Some(path) = rounded_rect(
                Rect::from_xywh(x, top, bar_width, height).unwrap_or(rect),
                bar_width * 0.5,
            ) {
                pixmap.fill_path(
                    &path,
                    &paint,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            }
            if converge < 0.9 && gate > 0.2 {
                let glow_rect = Rect::from_xywh(
                    x - 0.9 * scale,
                    top - 0.7 * scale,
                    bar_width + 1.8 * scale,
                    height + 1.4 * scale,
                );
                if let Some(glow_rect) = glow_rect
                    && let Some(path) = rounded_rect(glow_rect, (bar_width + 1.8 * scale) * 0.5)
                {
                    pixmap.fill_path(&path, &glow, FillRule::Winding, Transform::identity(), None);
                }
            }
        }
    }
}

/// cosmic-text で整形し、Swash のグリフを tiny-skia の Pixmap へ合成する。
///
/// テキストは変更時 (約 190ms 間隔) と DPI 変更時だけ整形する。
struct TextRenderer {
    font_system: FontSystem,
    cache: SwashCache,
    buffer: Buffer,
    cached: PreviewSnapshot,
    cached_width: f32,
    cached_scale: f32,
    lines: usize,
}

impl TextRenderer {
    fn new(scale: f32) -> Self {
        let mut font_system = FontSystem::new();
        let metrics = Metrics::new(PREVIEW_FONT_SIZE * scale, PREVIEW_LINE_HEIGHT * scale);
        let buffer = Buffer::new(&mut font_system, metrics);
        Self {
            font_system,
            cache: SwashCache::new(),
            buffer,
            cached: PreviewSnapshot::default(),
            cached_width: -1.0,
            cached_scale: -1.0,
            lines: 0,
        }
    }

    /// テキストを整形し、折返し後の総行数を返す。
    fn update(&mut self, snapshot: &PreviewSnapshot, width: f32, scale: f32) -> usize {
        if self.cached == *snapshot
            && (self.cached_width - width).abs() < 0.5
            && (self.cached_scale - scale).abs() < 0.001
        {
            return self.lines;
        }

        let metrics = Metrics::new(PREVIEW_FONT_SIZE * scale, PREVIEW_LINE_HEIGHT * scale);
        self.buffer.set_metrics_and_size(
            &mut self.font_system,
            metrics,
            Some(width.max(1.0)),
            None,
        );
        self.buffer
            .set_wrap(&mut self.font_system, Wrap::WordOrGlyph);

        let family = || Family::Name(PREVIEW_FONT_FAMILY);
        let base = Attrs::new().family(family()).color(PREVIEW_TEXT_COLOR);
        let text = Attrs::new().family(family()).color(PREVIEW_TEXT_COLOR);

        // 空のスパンは渡さない (行頭に余計なスパンを置かない)。
        // 確定・仮で色を分けず、同じ白のまま連結して描く。
        let mut spans: Vec<(&str, Attrs)> = Vec::with_capacity(2);
        if !snapshot.committed.is_empty() {
            spans.push((snapshot.committed.as_str(), text.clone()));
        }
        if !snapshot.tentative.is_empty() {
            spans.push((snapshot.tentative.as_str(), text));
        }
        self.buffer
            .set_rich_text(&mut self.font_system, spans, &base, Shaping::Advanced, None);
        self.lines = self.buffer.layout_runs().count();
        self.cached = snapshot.clone();
        self.cached_width = width;
        self.cached_scale = scale;
        self.lines
    }

    /// 最後の `visible_lines` 行だけをカプセル内へ描く。
    fn draw(&mut self, pixmap: &mut Pixmap, origin_x: f32, origin_y: f32, visible_lines: usize) {
        if self.lines == 0 || visible_lines == 0 {
            return;
        }
        let first = self.lines.saturating_sub(visible_lines);
        let mut first_top = None;
        for (index, run) in self.buffer.layout_runs().enumerate() {
            if index < first {
                continue;
            }
            let base_top = *first_top.get_or_insert(run.line_top);
            let offset_y = origin_y - base_top;
            for glyph in run.glyphs {
                let color = glyph.color_opt.unwrap_or(PREVIEW_TEXT_COLOR);
                let physical = glyph.physical((origin_x, offset_y + run.line_y), 1.0);
                self.cache.with_pixels(
                    &mut self.font_system,
                    physical.cache_key,
                    color,
                    |x, y, pixel| {
                        blend_text_pixel(pixmap, physical.x + x, physical.y + y, pixel);
                    },
                );
            }
        }
    }
}

/// テキストの被覆率を、tiny-skia の premultiplied RGBA へ合成する。
fn blend_text_pixel(pixmap: &mut Pixmap, x: i32, y: i32, color: TextColor) {
    let width = pixmap.width() as i32;
    let height = pixmap.height() as i32;
    if x < 0 || y < 0 || x >= width || y >= height {
        return;
    }
    let [src_r, src_g, src_b, src_a] = color.as_rgba();
    if src_a == 0 {
        return;
    }
    let offset = ((y * width + x) * 4) as usize;
    let data = pixmap.data_mut();
    let source_alpha = src_a as u32;
    let inverse = 255 - source_alpha;
    data[offset] = ((src_r as u32 * source_alpha + data[offset] as u32 * inverse) / 255) as u8;
    data[offset + 1] =
        ((src_g as u32 * source_alpha + data[offset + 1] as u32 * inverse) / 255) as u8;
    data[offset + 2] =
        ((src_b as u32 * source_alpha + data[offset + 2] as u32 * inverse) / 255) as u8;
    data[offset + 3] = (source_alpha + data[offset + 3] as u32 * inverse / 255) as u8;
}

impl Drop for Ctx {
    fn drop(&mut self) {
        if let Some(surface) = self.surface.take() {
            drop(surface);
        }
    }
}

/// 32bit BGRA の DIB とメモリ DC。
struct Surface {
    mem_dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
}

impl Surface {
    fn new(width: u32, height: u32) -> Option<Self> {
        // SAFETY: 画面 DC から互換 DC と DIB を作る。
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            if screen.is_null() {
                return None;
            }
            let mem_dc = CreateCompatibleDC(screen);
            if mem_dc.is_null() {
                ReleaseDC(std::ptr::null_mut(), screen);
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..BITMAPINFOHEADER::default()
                },
                ..BITMAPINFO::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(
                screen,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            );
            ReleaseDC(std::ptr::null_mut(), screen);
            if bitmap.is_null() || bits.is_null() {
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                DeleteDC(mem_dc);
                return None;
            }
            let previous = SelectObject(mem_dc, bitmap);
            Some(Self {
                mem_dc,
                bitmap,
                previous,
                bits: bits.cast(),
                width,
                height,
            })
        }
    }

    /// RGBA を BGRA へ並べ替えて `UpdateLayeredWindow` へ渡す。
    fn update(&self, hwnd: HWND, pixmap: &Pixmap, blend: &BLENDFUNCTION) {
        let source = pixmap.data();
        let pixels = self.width as usize * self.height as usize;
        if source.len() < pixels * 4 {
            return;
        }
        // tiny-skia は RGBA、UpdateLayeredWindow は BGRA を期待する。
        // SAFETY: DIB のビット列は width*height*4 バイト確保済み。
        let destination = unsafe { std::slice::from_raw_parts_mut(self.bits, pixels * 4) };
        for index in 0..pixels {
            let offset = index * 4;
            destination[offset] = source[offset + 2];
            destination[offset + 1] = source[offset + 1];
            destination[offset + 2] = source[offset];
            destination[offset + 3] = source[offset + 3];
        }

        let size = SIZE {
            cx: self.width as i32,
            cy: self.height as i32,
        };
        let point = POINT { x: 0, y: 0 };
        // SAFETY: すべてのハンドルとバッファは有効。
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            if screen.is_null() {
                return;
            }
            let ok = UpdateLayeredWindow(
                hwnd,
                screen,
                std::ptr::null(),
                &size,
                self.mem_dc,
                &point,
                0,
                blend,
                ULW_ALPHA,
            );
            let error = GetLastError();
            ReleaseDC(std::ptr::null_mut(), screen);
            if ok == 0 {
                crate::debug!("UpdateLayeredWindow に失敗しました (error={error})");
            }
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: この Surface が作成した GDI オブジェクトだけを解放する。
        unsafe {
            SelectObject(self.mem_dc, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.mem_dc);
        }
    }
}

/// 決定的な疑似ノイズ (-1.0..=1.0)。乱数クレートを増やさず微小な揺らぎを作る。
fn noise(seed: f32) -> f32 {
    let value = (seed * 12.9898).sin() * 43_758.547;
    (value - value.floor()) * 2.0 - 1.0
}

fn close_center(rect: Rect, scale: f32) -> (f32, f32) {
    (rect.right() + 9.0 * scale, rect.top() + rect.height() * 0.5)
}

fn pixel_size(window_width: f32, window_height: f32, scale: f32) -> (i32, i32) {
    (
        (window_width * scale).round().max(1.0) as i32,
        (window_height * scale).round().max(1.0) as i32,
    )
}

/// プレビューカプセルの幅 (論理 px)。
fn preview_capsule_width() -> f32 {
    PREVIEW_WIDTH - PREVIEW_SIDE_MARGIN * 2.0
}

/// 行数に応じたカプセルの高さ (論理 px)。最大 2 行で頭打ちにする。
fn preview_capsule_height(lines: usize) -> f32 {
    let lines = lines.clamp(1, PREVIEW_MAX_LINES);
    lines as f32 * PREVIEW_LINE_HEIGHT + PREVIEW_PADDING_Y * 2.0
}

/// カプセル内で本文が折り返せる幅 (論理 px)。
fn preview_text_width() -> f32 {
    preview_capsule_width() - PREVIEW_TEXT_LEFT - PREVIEW_PADDING_X
}

/// プレビュー行数に応じたウィンドウの論理サイズ。
///
/// カプセルの下端は `PREVIEW_BOTTOM_MARGIN` で固定し、行が増えた分だけ上へ伸びる。
fn preview_window_size(lines: usize) -> (f32, f32) {
    if lines == 0 {
        return (WINDOW_WIDTH, WINDOW_HEIGHT);
    }
    let height = PREVIEW_TOP_MARGIN + preview_capsule_height(lines) + PREVIEW_BOTTOM_MARGIN;
    (PREVIEW_WIDTH, height)
}

fn content_rect(width: f32, height: f32, scale: f32) -> Rect {
    let width = (width * scale).max(1.0);
    let height_px = (height * scale).max(1.0);
    // 待機ラインは画面下端寄りに置く。ピルへ展開するにつれて中央へ戻す。
    let gate = ((height - IDLE_HEIGHT) / (ACTIVE_HEIGHT - IDLE_HEIGHT)).clamp(0.0, 1.0);
    let drop = (1.0 - gate) * 8.0 * scale;
    Rect::from_xywh(
        (WINDOW_WIDTH * scale - width) * 0.5,
        (WINDOW_HEIGHT * scale - height_px) * 0.5 + drop,
        width,
        height_px,
    )
    .unwrap_or_else(|| Rect::from_xywh(0.0, 0.0, 1.0, 1.0).expect("1x1 の有効な矩形"))
}

fn shadow_paths(rect: Rect, scale: f32, radius: f32) -> Vec<Path> {
    let mut paths = Vec::with_capacity(7);
    for step in 0..7 {
        let expand = (6.0 - step as f32) * 1.15 * scale;
        let Some(expanded) = Rect::from_xywh(
            rect.left() - expand,
            rect.top() - expand + 2.0 * scale,
            rect.width() + expand * 2.0,
            rect.height() + expand * 2.0,
        ) else {
            continue;
        };
        if let Some(path) = rounded_rect(expanded, radius + expand) {
            paths.push(path);
        }
    }
    paths
}

/// 角丸長方形。`PathBuilder` の `round_rect` が無いため自前で組み立てる。
fn rounded_rect(rect: Rect, radius: f32) -> Option<Path> {
    let r = radius.min(rect.width() * 0.5).min(rect.height() * 0.5);
    let k = 0.552_284_8 * r;
    let mut builder = PathBuilder::new();
    builder.move_to(rect.left() + r, rect.top());
    builder.line_to(rect.right() - r, rect.top());
    builder.cubic_to(
        rect.right() - r + k,
        rect.top(),
        rect.right(),
        rect.top() + r - k,
        rect.right(),
        rect.top() + r,
    );
    builder.line_to(rect.right(), rect.bottom() - r);
    builder.cubic_to(
        rect.right(),
        rect.bottom() - r + k,
        rect.right() - r + k,
        rect.bottom(),
        rect.right() - r,
        rect.bottom(),
    );
    builder.line_to(rect.left() + r, rect.bottom());
    builder.cubic_to(
        rect.left() + r - k,
        rect.bottom(),
        rect.left(),
        rect.bottom() - r + k,
        rect.left(),
        rect.bottom() - r,
    );
    builder.line_to(rect.left(), rect.top() + r);
    builder.cubic_to(
        rect.left(),
        rect.top() + r - k,
        rect.left() + r - k,
        rect.top(),
        rect.left() + r,
        rect.top(),
    );
    builder.close();
    builder.finish()
}

fn bar_shader(start: f32, end: f32) -> Shader<'static> {
    let stops = vec![
        GradientStop::new(0.0, Color::from_rgba8(103, 232, 249, 255)),
        GradientStop::new(0.52, Color::from_rgba8(129, 140, 248, 255)),
        GradientStop::new(1.0, Color::from_rgba8(167, 139, 250, 255)),
    ];
    LinearGradient::new(
        tiny_skia::Point::from_xy(start, 0.0),
        tiny_skia::Point::from_xy(end, 0.0),
        stops,
        SpreadMode::Pad,
        Transform::identity(),
    )
    .unwrap_or_else(|| Shader::SolidColor(Color::from_rgba8(129, 140, 248, 255)))
}

fn glow_shader(start: f32, end: f32) -> Shader<'static> {
    let stops = vec![
        GradientStop::new(0.0, Color::from_rgba8(103, 232, 249, 26)),
        GradientStop::new(1.0, Color::from_rgba8(167, 139, 250, 20)),
    ];
    LinearGradient::new(
        tiny_skia::Point::from_xy(start, 0.0),
        tiny_skia::Point::from_xy(end, 0.0),
        stops,
        SpreadMode::Pad,
        Transform::identity(),
    )
    .unwrap_or_else(|| Shader::SolidColor(Color::from_rgba8(129, 140, 248, 30)))
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    let (mouse_x, mouse_y) = client_point(lparam);
    match message {
        WM_NCHITTEST => {
            // WM_NCHITTEST の座標だけはスクリーン座標。クライアント座標へ直す。
            let mut local = POINT {
                x: mouse_x as i32,
                y: mouse_y as i32,
            };
            // SAFETY: local は有効な出力先。
            unsafe {
                ScreenToClient(hwnd, &mut local);
            }
            // SAFETY: GWLP_USERDATA はこのウィンドウの Ctx を指す。
            if let Some(ctx) = unsafe { ctx(hwnd) }
                && ctx.enabled.load(Ordering::Relaxed)
                && ctx.visible
                && ctx.is_hit(local.x as f32, local.y as f32)
            {
                return HTCLIENT as isize;
            }
            if let Some(ctx) = unsafe { ctx(hwnd) } {
                ctx.on_mouse_leave();
            }
            return HTTRANSPARENT as isize;
        }
        WM_MOUSEMOVE => {
            // SAFETY: 同上。
            if let Some(ctx) = unsafe { ctx(hwnd) } {
                ctx.on_mouse_move(mouse_x, mouse_y);
            }
            return 0;
        }
        WM_MOUSELEAVE => {
            // SAFETY: 同上。
            if let Some(ctx) = unsafe { ctx(hwnd) } {
                ctx.on_mouse_leave();
            }
            return 0;
        }
        WM_LBUTTONDOWN => return 0,
        WM_LBUTTONUP => {
            // SAFETY: 同上。
            if let Some(ctx) = unsafe { ctx(hwnd) } {
                ctx.on_click(mouse_x, mouse_y);
            }
            return 0;
        }
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
        WM_ERASEBKGND => return 1,
        WM_TIMER => {
            // SAFETY: ウィンドウ生成時に Ctx を GWLP_USERDATA へ格納している。
            if let Some(ctx) = unsafe { ctx(hwnd) } {
                ctx.tick();
            }
            return 0;
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            // SAFETY: 同上。
            if let Some(ctx) = unsafe { ctx(hwnd) } {
                ctx.reposition();
            }
            return 0;
        }
        WM_DESTROY => {
            // SAFETY: SetTimer で作成したタイマーを破棄し、Ctx を回収する。
            unsafe {
                KillTimer(hwnd, TIMER_ID);
                let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Ctx;
                if !pointer.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(pointer));
                }
            }
            return 0;
        }
        _ => {}
    }
    let _ = wparam;
    let _ = lparam;
    // SAFETY: 既定処理へ委譲する。
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn client_point(lparam: isize) -> (f32, f32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as f32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as f32;
    (x, y)
}

unsafe fn ctx(hwnd: HWND) -> Option<&'static mut Ctx> {
    // SAFETY: GWLP_USERDATA は生成時に設定した Box<Ctx> のポインタ。
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Ctx;
    // SAFETY: ポインタはウィンドウが存続する間だけ有効。
    unsafe { pointer.as_mut() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_is_one_capsule_of_at_most_two_lines() {
        // テキストが無い待機中は従来のコンパクトなピルのまま。
        assert_eq!(preview_window_size(0), (WINDOW_WIDTH, WINDOW_HEIGHT));

        let capsule = preview_capsule_width();
        assert!(capsule < PREVIEW_WIDTH, "カプセルがウィンドウ幅いっぱい");
        assert!(capsule > ACTIVE_WIDTH, "ピルより広がらない");
        assert_eq!(preview_window_size(1).0, PREVIEW_WIDTH);
        assert_eq!(preview_window_size(2).0, PREVIEW_WIDTH);

        let one = preview_window_size(1).1;
        let two = preview_window_size(2).1;
        assert!(two > one, "2行目で高くならない");
        assert_eq!(
            preview_window_size(3),
            preview_window_size(2),
            "3行以上は2行に頭打ちにならない"
        );
        assert_eq!(
            two,
            PREVIEW_TOP_MARGIN + preview_capsule_height(PREVIEW_MAX_LINES) + PREVIEW_BOTTOM_MARGIN
        );
        assert!(two < 80.0, "2行カプセルが高すぎる: {two}");

        // 下端を固定したまま上へ伸びる。
        assert_eq!(
            two - PREVIEW_BOTTOM_MARGIN,
            PREVIEW_TOP_MARGIN + preview_capsule_height(PREVIEW_MAX_LINES)
        );
    }

    #[test]
    fn unchanged_idle_frame_does_not_request_redraw() {
        let frame = FrameSample {
            state: VisualState::Idle,
            level: 0.0,
            preview_generation: 1,
            preview_lines: 0,
            window_width: WINDOW_WIDTH,
            window_height: WINDOW_HEIGHT,
            width: IDLE_WIDTH,
            height: IDLE_HEIGHT,
            alpha: 1.0,
            hover_t: 0.0,
            visible: true,
        };
        assert!(!frame_changed(&frame, &frame));

        let mut changed = frame;
        changed.level = 0.2;
        assert!(frame_changed(&frame, &changed), "レベル変化を検出しない");
        let mut changed = frame;
        changed.preview_generation = 2;
        assert!(
            frame_changed(&frame, &changed),
            "プレビュー世代を検出しない"
        );
        let mut changed = frame;
        changed.state = VisualState::Recording;
        assert!(frame_changed(&frame, &changed), "状態変化を検出しない");
    }

    #[test]
    fn idle_timer_is_slower_than_active_timer() {
        assert_eq!(
            timer_interval_ms(false, false, false, false),
            HIDDEN_TIMER_MS
        );
        assert_eq!(timer_interval_ms(true, true, false, false), IDLE_TIMER_MS);
        assert_eq!(timer_interval_ms(true, true, true, false), ACTIVE_TIMER_MS);
        assert_eq!(timer_interval_ms(true, true, false, true), ACTIVE_TIMER_MS);
        assert_eq!(
            timer_interval_ms(false, true, false, false),
            ACTIVE_TIMER_MS
        );
    }

    #[test]
    fn renders_all_text_white_without_shadow() {
        let snapshot = PreviewSnapshot {
            committed: "確定したテキスト".to_string(),
            tentative: "仮の続き".to_string(),
        };
        let mut renderer = TextRenderer::new(1.0);
        let lines = renderer.update(&snapshot, preview_text_width(), 1.0);
        assert!(lines >= 1, "テキストが整形されていない");

        for run in renderer.buffer.layout_runs() {
            for glyph in run.glyphs {
                assert_eq!(
                    glyph.color_opt,
                    Some(PREVIEW_TEXT_COLOR),
                    "確定・仮で色が分かれている"
                );
            }
        }

        let mut pixmap = Pixmap::new(460, 120).expect("pixmap");
        pixmap.fill(Color::TRANSPARENT);
        renderer.draw(&mut pixmap, 16.0, 10.0, lines);

        let mut painted = 0;
        for pixel in pixmap.data().as_chunks::<4>().0 {
            if pixel[3] == 0 {
                continue;
            }
            painted += 1;
            // 白のみを描くので、被覆率ぶんの同値 RGB とアルファだけが残る。
            assert_eq!(pixel[0], pixel[1], "色付きのピクセルが混ざっている");
            assert_eq!(pixel[1], pixel[2], "色付きのピクセルが混ざっている");
            assert_eq!(pixel[0], pixel[3], "影など別色のピクセルが混ざっている");
        }
        assert!(painted > 0, "テキストが1ピクセルも描かれていない");
    }
}
