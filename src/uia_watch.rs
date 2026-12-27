//! UI Automation で貼り付け先の入力欄を監視し、自動辞書へ学習を渡す。
//!
//! 監視は専用スレッドで行い、録音・推論・貼り付けをブロックしない。
//! 入力欄の読み取りはパスワード欄を検出した時点で中止し、取得したテキストは
//! 差分計算のためだけに使い、ログ・ファイルへは書き出さない。

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::app::Shared;
use crate::auto_dict::{self, AutoPair, CorrectionSession, ObserveOutcome, SessionStep};
use crate::{debug, info};

use windows::Win32::Foundation::VARIANT_BOOL;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Variant::{
    VARIANT, VT_BOOL, VT_I4, VT_I8, VT_INT, VT_UI4, VT_UI8, VT_UINT,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern,
    IUIAutomationValuePattern, TreeScope_Descendants, UIA_ControlTypePropertyId,
    UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_HasKeyboardFocusPropertyId,
    UIA_IsPasswordPropertyId, UIA_NativeWindowHandlePropertyId, UIA_ProcessIdPropertyId,
    UIA_TextPatternId, UIA_ValuePatternId,
};
use windows::core::IUnknown;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ES_PASSWORD, GWL_STYLE, GetForegroundWindow, GetWindowLongW, GetWindowThreadProcessId,
};

/// 監視スレッドへの指示。
pub(crate) enum WatchCommand {
    /// 貼り付けが成功した。貼り付け先ウィンドウと貼り付けた本文を渡す。
    Pasted { target: usize, pasted: String },
    /// 監視スレッドを終了する。
    Shutdown,
}

/// 貼り付け直後の入力欄を再読込する間隔。
const POLL_INTERVAL: Duration = Duration::from_millis(120);
/// 書き直しが始まるのを待つ時間が過ぎた後の再読込間隔。
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(300);
/// 貼り付けからこの時間までは `POLL_INTERVAL`、以降は `IDLE_POLL_INTERVAL`。
const FAST_POLL_WINDOW: Duration = Duration::from_secs(3);
/// 貼り付け直後、入力欄に貼り付けた本文が現れるまで待つ上限。
const BASELINE_WAIT: Duration = Duration::from_millis(2_500);
/// 1 回の貼り付けで監視を続ける上限。編集が無ければ静かに終了する。
const SESSION_LIFETIME: Duration = Duration::from_secs(20);
/// 入力欄から読む最大文字数。これを超える欄は監視対象から外す。
const MAX_FIELD_CHARS: usize = 8_192;

/// 入力欄の読み取り結果。取得できなかった理由はログにも本文を残さない。
enum FieldRead {
    Text(String),
    Skip(SkipReason),
}

impl std::fmt::Debug for FieldRead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(_) => formatter.write_str("FieldRead::Text(<redacted>)"),
            Self::Skip(reason) => formatter
                .debug_tuple("FieldRead::Skip")
                .field(reason)
                .finish(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkipReason {
    Password,
    Unsupported,
    FocusLost,
    TooLong,
    Error,
}

/// UI Automation クライアント。監視スレッドごとに 1 つ作る。
struct UiaClient {
    automation: IUIAutomation,
    _com: ComGuard,
}

struct ComGuard(bool);

impl ComGuard {
    fn init_mta() -> Self {
        // 既に別 apartment で初期化済みでも、そのまま UIA を使える場合がある。
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

impl UiaClient {
    fn new() -> Result<Self, String> {
        let com = ComGuard::init_mta();
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None::<&IUnknown>, CLSCTX_ALL) }
                .map_err(|exc| format!("UI Automation を初期化できません: {exc}"))?;
        Ok(Self {
            automation,
            _com: com,
        })
    }

    /// 前面ウィンドウ `target` の、現在フォーカスされている入力欄を読む。
    fn read_focused_text(&self, target: usize) -> FieldRead {
        if target == 0 {
            return FieldRead::Skip(SkipReason::FocusLost);
        }
        let foreground = unsafe { GetForegroundWindow() } as usize;
        if foreground != target {
            return FieldRead::Skip(SkipReason::FocusLost);
        }
        let mut pid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(target as *mut core::ffi::c_void, &mut pid);
        }
        if pid == 0 {
            return FieldRead::Skip(SkipReason::FocusLost);
        }
        let element = match unsafe { self.automation.GetFocusedElement() } {
            Ok(element) => element,
            Err(_) => return FieldRead::Skip(SkipReason::Error),
        };
        let Some(element_pid) = query_i64(&element, UIA_ProcessIdPropertyId) else {
            return FieldRead::Skip(SkipReason::Error);
        };
        if element_pid as u32 != pid {
            return FieldRead::Skip(SkipReason::FocusLost);
        }
        let read = read_element_text(&element);
        if matches!(read, FieldRead::Skip(SkipReason::Unsupported))
            && let Some(focused_edit) = self.find_focused_edit(&element)
        {
            return read_element_text(&focused_edit);
        }
        read
    }

    /// フォーカス要素がブラウザのウィンドウ枠などのコンテナを返す実装向け。
    /// 子孫からキーボードフォーカスを持つ Edit を探して読む。
    fn find_focused_edit(&self, element: &IUIAutomationElement) -> Option<IUIAutomationElement> {
        unsafe {
            let type_condition = self
                .automation
                .CreatePropertyCondition(
                    UIA_ControlTypePropertyId,
                    &i32_variant(UIA_EditControlTypeId.0),
                )
                .ok()?;
            let focus_condition = self
                .automation
                .CreatePropertyCondition(UIA_HasKeyboardFocusPropertyId, &bool_variant(true))
                .ok()?;
            let condition = self
                .automation
                .CreateAndCondition(&type_condition, &focus_condition)
                .ok()?;
            element.FindFirst(TreeScope_Descendants, &condition).ok()
        }
    }

    #[cfg(test)]
    fn read_handle_text(&self, hwnd: usize) -> FieldRead {
        let Ok(element) = (unsafe {
            self.automation
                .ElementFromHandle(windows::Win32::Foundation::HWND(
                    hwnd as *mut core::ffi::c_void,
                ))
        }) else {
            return FieldRead::Skip(SkipReason::Error);
        };
        read_element_text(&element)
    }
}

/// 要素から入力欄のテキストを読む。パスワード欄は値を読む前に必ず拒否する。
fn read_element_text(element: &IUIAutomationElement) -> FieldRead {
    // 1. UIA のパスワード属性。取得できない場合は安全側に倒して読まない。
    let Some(is_password) = query_bool(element, UIA_IsPasswordPropertyId) else {
        return FieldRead::Skip(SkipReason::Error);
    };
    if is_password {
        return FieldRead::Skip(SkipReason::Password);
    }
    // 2. Win32 の ES_PASSWORD も確認する。UIA 側の属性が古い実装でも防ぐ。
    if let Some(hwnd) = query_i64(element, UIA_NativeWindowHandlePropertyId)
        && hwnd != 0
    {
        let style =
            unsafe { GetWindowLongW(hwnd as usize as *mut core::ffi::c_void, GWL_STYLE) } as u32;
        if style & ES_PASSWORD as u32 != 0 {
            return FieldRead::Skip(SkipReason::Password);
        }
    }
    // 3. 編集可能なテキスト系コントロールだけを対象にする。
    let Some(control_type) = query_i32(element, UIA_ControlTypePropertyId) else {
        return FieldRead::Skip(SkipReason::Unsupported);
    };
    if control_type != UIA_EditControlTypeId.0 && control_type != UIA_DocumentControlTypeId.0 {
        return FieldRead::Skip(SkipReason::Unsupported);
    }
    // 4. Edit は ValuePattern、Document は TextPattern を優先する。
    //    Chrome の Document は ValuePattern にページ URL を返すため、
    //    Document で ValuePattern を先に読むと本文を取り違える。
    let is_document = control_type == UIA_DocumentControlTypeId.0;
    if is_document {
        if let Some(read) = read_text_pattern(element) {
            return read;
        }
        if let Some(read) = read_value_pattern(element) {
            return read;
        }
    } else {
        if let Some(read) = read_value_pattern(element) {
            return read;
        }
        if let Some(read) = read_text_pattern(element) {
            return read;
        }
    }
    FieldRead::Skip(SkipReason::Unsupported)
}

fn read_value_pattern(element: &IUIAutomationElement) -> Option<FieldRead> {
    let pattern =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
            .ok()?;
    let value = unsafe { pattern.CurrentValue() }.ok()?;
    Some(checked_text(String::from_utf16_lossy(&value)))
}

fn read_text_pattern(element: &IUIAutomationElement) -> Option<FieldRead> {
    let pattern =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
            .ok()?;
    let range = unsafe { pattern.DocumentRange() }.ok()?;
    let text = unsafe { range.GetText(MAX_FIELD_CHARS as i32 + 1) }.ok()?;
    Some(checked_text(String::from_utf16_lossy(&text)))
}

fn i32_variant(value: i32) -> VARIANT {
    let mut variant: VARIANT = unsafe { std::mem::zeroed() };
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_I4;
        inner.Anonymous.lVal = value;
    }
    variant
}

fn bool_variant(value: bool) -> VARIANT {
    let mut variant: VARIANT = unsafe { std::mem::zeroed() };
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = VARIANT_BOOL::from(value);
    }
    variant
}

fn checked_text(text: String) -> FieldRead {
    if text.chars().count() > MAX_FIELD_CHARS {
        FieldRead::Skip(SkipReason::TooLong)
    } else {
        FieldRead::Text(text)
    }
}

fn query_bool(
    element: &IUIAutomationElement,
    id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<bool> {
    let value = unsafe { element.GetCurrentPropertyValue(id) }.ok()?;
    variant_bool(&value)
}

fn query_i32(
    element: &IUIAutomationElement,
    id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<i32> {
    let value = unsafe { element.GetCurrentPropertyValue(id) }.ok()?;
    variant_i32(&value)
}

fn query_i64(
    element: &IUIAutomationElement,
    id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<i64> {
    let value = unsafe { element.GetCurrentPropertyValue(id) }.ok()?;
    variant_i64(&value)
}

fn variant_vt(value: &VARIANT) -> u16 {
    let inner = unsafe { &value.Anonymous.Anonymous };
    inner.vt.0
}

fn variant_bool(value: &VARIANT) -> Option<bool> {
    if variant_vt(value) != VT_BOOL.0 {
        return None;
    }
    let inner = unsafe { &value.Anonymous.Anonymous };
    let raw = unsafe { inner.Anonymous.boolVal };
    Some(raw != VARIANT_BOOL(0))
}

fn variant_i32(value: &VARIANT) -> Option<i32> {
    let vt = variant_vt(value);
    if vt == VT_I4.0 || vt == VT_INT.0 {
        let inner = unsafe { &value.Anonymous.Anonymous };
        return Some(unsafe { inner.Anonymous.lVal });
    }
    if vt == VT_UI4.0 || vt == VT_UINT.0 {
        let inner = unsafe { &value.Anonymous.Anonymous };
        return Some(unsafe { inner.Anonymous.ulVal } as i32);
    }
    None
}

fn variant_i64(value: &VARIANT) -> Option<i64> {
    let vt = variant_vt(value);
    if vt == VT_I8.0 {
        let inner = unsafe { &value.Anonymous.Anonymous };
        return Some(unsafe { inner.Anonymous.llVal });
    }
    if vt == VT_UI8.0 {
        let inner = unsafe { &value.Anonymous.Anonymous };
        return Some(unsafe { inner.Anonymous.ullVal } as i64);
    }
    variant_i32(value).map(i64::from)
}

fn log_outcome(outcome: ObserveOutcome) {
    match outcome {
        ObserveOutcome::Recorded => {
            info!("自動辞書: 修正パターンを記録しました");
        }
        ObserveOutcome::Promoted => {
            info!("自動辞書: 修正パターンを自動登録しました");
        }
        ObserveOutcome::Already => {}
        ObserveOutcome::Blocked => {
            debug!("自動辞書: ブロック済みのペアを無視しました");
        }
        ObserveOutcome::IgnoredManual => {
            debug!("自動辞書: 手動辞書にあるキーのため学習しません");
        }
        ObserveOutcome::Conflict => {
            debug!("自動辞書: 同じ誤変換に別の修正があるため無視しました");
        }
        ObserveOutcome::Invalid => {
            debug!("自動辞書: 学習条件を満たさないため無視しました");
        }
    }
}

struct WatchSession {
    target: usize,
    session: CorrectionSession,
    started: Instant,
    baseline_deadline: Instant,
    deadline: Instant,
    last_skip: Option<SkipReason>,
}

impl WatchSession {
    fn new(target: usize, pasted: String, now: Instant) -> Self {
        Self {
            target,
            session: CorrectionSession::new(pasted),
            started: now,
            baseline_deadline: now + BASELINE_WAIT,
            deadline: now + SESSION_LIFETIME,
            last_skip: None,
        }
    }

    /// 貼り付け直後は素早く、時間が経つほど間隔を広げて UIA 呼び出しを抑える。
    fn poll_interval(&self, now: Instant) -> Duration {
        if now.saturating_duration_since(self.started) < FAST_POLL_WINDOW {
            POLL_INTERVAL
        } else {
            IDLE_POLL_INTERVAL
        }
    }
}

/// 監視スレッドの本体。`WatchCommand` を受け取り、貼り付け後の入力欄編集を監視する。
pub(crate) fn run_monitor(shared: Arc<Shared>, rx: Receiver<WatchCommand>) {
    let mut client: Option<UiaClient> = None;
    let mut uia_unavailable = false;
    let mut session: Option<WatchSession> = None;
    let mut next_poll: Option<Instant> = None;

    loop {
        if shared.is_shutting_down() {
            break;
        }
        let wait = match (session.is_some(), next_poll) {
            (true, Some(at)) => Some(at.saturating_duration_since(Instant::now())),
            (true, None) => Some(Duration::ZERO),
            (false, _) => None,
        };
        let command = match wait {
            // 待機中でも shutting_down の変化を確認できるよう短く区切る。
            None => match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
        };
        match command {
            Some(WatchCommand::Shutdown) => break,
            Some(WatchCommand::Pasted { target, pasted }) => {
                if shared.is_shutting_down() {
                    break;
                }
                if !shared.snapshot().auto_dictionary {
                    session = None;
                    next_poll = None;
                    continue;
                }
                session = Some(WatchSession::new(target, pasted, Instant::now()));
                next_poll = Some(Instant::now());
                continue;
            }
            None => {}
        }
        if shared.is_shutting_down() {
            break;
        }
        let Some(current) = session.as_mut() else {
            next_poll = None;
            continue;
        };
        if !shared.snapshot().auto_dictionary {
            current.session.clear();
            session = None;
            next_poll = None;
            continue;
        }
        let now = Instant::now();
        if (!current.session.has_baseline() && now >= current.baseline_deadline)
            || now >= current.deadline
        {
            current.session.clear();
            session = None;
            next_poll = None;
            continue;
        }
        if client.is_none() {
            if uia_unavailable {
                session = None;
                next_poll = None;
                continue;
            }
            match UiaClient::new() {
                Ok(created) => client = Some(created),
                Err(exc) => {
                    debug!("自動辞書: {exc}");
                    uia_unavailable = true;
                    session = None;
                    next_poll = None;
                    continue;
                }
            }
        }
        let Some(current_client) = client.as_ref() else {
            continue;
        };
        match current_client.read_focused_text(current.target) {
            FieldRead::Text(text) => {
                current.last_skip = None;
                match current.session.feed(text, now) {
                    SessionStep::Waiting | SessionStep::Pending => {}
                    SessionStep::Finished(candidate) => {
                        if let Some(pair) = candidate {
                            handle_candidate(&shared, &pair);
                        }
                        current.session.clear();
                        session = None;
                        next_poll = None;
                        continue;
                    }
                }
            }
            FieldRead::Skip(reason) => {
                if matches!(reason, SkipReason::Password | SkipReason::TooLong) {
                    debug!("自動辞書: 入力欄を監視できません ({reason:?})");
                    current.session.clear();
                    session = None;
                    next_poll = None;
                } else {
                    // 前面ウィンドウの一時的な切り替えや UIA の一過性の
                    // 失敗で監視を打ち切らず、期限まで再試行する。
                    if current.last_skip != Some(reason) {
                        debug!("自動辞書: 入力欄を監視できません ({reason:?})");
                        current.last_skip = Some(reason);
                    }
                    next_poll = Some(now + current.poll_interval(now));
                }
                continue;
            }
        }
        if (!current.session.has_baseline() && now >= current.baseline_deadline)
            || now >= current.deadline
        {
            current.session.clear();
            session = None;
            next_poll = None;
            continue;
        }
        next_poll = Some(now + current.poll_interval(now));
    }
}

fn handle_candidate(shared: &Shared, pair: &AutoPair) {
    if !auto_dict::is_misconversion(pair, crate::ime::reading) {
        debug!("自動辞書: 読みが一致しないため学習しません");
        return;
    }
    let outcome = shared.observe_auto_correction(&pair.from, &pair.to);
    log_outcome(outcome);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Sender, channel};
    use std::thread;

    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, MSG, PM_REMOVE,
        PeekMessageW, SW_SHOW, SetWindowTextW, ShowWindow, WM_QUIT, WS_CHILD, WS_OVERLAPPEDWINDOW,
        WS_VISIBLE,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 実 Win32 Edit コントロールを持つトップレベルウィンドウを別スレッドで作る。
    struct TestEditWindow {
        edit: usize,
        stop: Option<Sender<()>>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl TestEditWindow {
        fn spawn(password: bool, text: &str) -> Self {
            let (ready_tx, ready_rx) = channel();
            let (stop_tx, stop_rx) = channel::<()>();
            let text = text.to_string();
            let thread = thread::Builder::new()
                .name("uia-test-edit-window".to_string())
                .spawn(move || unsafe {
                    let hinstance = GetModuleHandleW(std::ptr::null());
                    let top_class = wide("STATIC");
                    let title = wide("BAREVoiceJP UIA test");
                    let top = CreateWindowExW(
                        0,
                        top_class.as_ptr(),
                        title.as_ptr(),
                        WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                        80,
                        80,
                        260,
                        100,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        hinstance,
                        std::ptr::null(),
                    );
                    assert!(!top.is_null(), "トップレベルウィンドウを作成できない");
                    let edit_class = wide("EDIT");
                    let content = wide(&text);
                    let mut style = WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL as u32;
                    if password {
                        style |= ES_PASSWORD as u32;
                    }
                    let edit = CreateWindowExW(
                        0,
                        edit_class.as_ptr(),
                        content.as_ptr(),
                        style,
                        0,
                        0,
                        240,
                        28,
                        top,
                        std::ptr::null_mut(),
                        hinstance,
                        std::ptr::null(),
                    );
                    assert!(!edit.is_null(), "Edit コントロールを作成できない");
                    SetWindowTextW(edit, content.as_ptr());
                    ShowWindow(top, SW_SHOW);
                    let _ = ready_tx.send((edit as usize, top as usize));
                    let mut msg: MSG = std::mem::zeroed();
                    loop {
                        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                            if msg.message == WM_QUIT {
                                break;
                            }
                            DispatchMessageW(&msg);
                        }
                        if stop_rx.try_recv().is_ok() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    DestroyWindow(edit);
                    DestroyWindow(top);
                })
                .expect("テストウィンドウスレッドを開始できない");
            let (edit, _top) = ready_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("テストウィンドウの準備を待てない");
            Self {
                edit,
                stop: Some(stop_tx),
                thread: Some(thread),
            }
        }

        fn set_text(&self, text: &str) {
            let wide = wide(text);
            unsafe {
                SetWindowTextW(self.edit as *mut core::ffi::c_void, wide.as_ptr());
            }
            // UIA プロバイダが WM_SETTEXT を反映するまで短く待つ。
            thread::sleep(Duration::from_millis(20));
        }
    }

    impl Drop for TestEditWindow {
        fn drop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[test]
    fn poll_interval_backs_off_after_fast_window() {
        let now = Instant::now();
        let session = WatchSession::new(1, "今日は雨です".to_string(), now);
        assert_eq!(session.poll_interval(now), POLL_INTERVAL);
        assert_eq!(
            session.poll_interval(now + FAST_POLL_WINDOW - Duration::from_millis(1)),
            POLL_INTERVAL
        );
        assert_eq!(
            session.poll_interval(now + FAST_POLL_WINDOW),
            IDLE_POLL_INTERVAL
        );
    }

    #[test]
    fn field_read_debug_redacts_field_text() {
        let read = FieldRead::Text("入力欄の秘密".to_string());
        assert!(!format!("{read:?}").contains("入力欄の秘密"));
        assert!(format!("{:?}", FieldRead::Skip(SkipReason::Password)).contains("Password"));
    }

    #[test]
    fn real_uia_reads_normal_edit_and_rejects_password_edit() {
        let normal = TestEditWindow::spawn(false, "今日は雨です");
        let password = TestEditWindow::spawn(true, "secret-password");
        let client = UiaClient::new().expect("実 UIA を初期化できない");

        match client.read_handle_text(normal.edit) {
            FieldRead::Text(text) => assert_eq!(text, "今日は雨です"),
            other => panic!("通常 Edit を読めない: {other:?}"),
        }
        match client.read_handle_text(password.edit) {
            FieldRead::Skip(SkipReason::Password) => {}
            other => panic!("パスワード欄を読んでしまった: {other:?}"),
        }
        normal.set_text("今日は飴です");
        match client.read_handle_text(normal.edit) {
            FieldRead::Text(text) => assert_eq!(text, "今日は飴です"),
            other => panic!("更新後の通常 Edit を読めない: {other:?}"),
        }
    }

    #[test]
    fn real_uia_edit_diff_promotes_after_second_observation() {
        let window = TestEditWindow::spawn(false, "今日は雨です");
        let client = UiaClient::new().expect("実 UIA を初期化できない");
        let mut dictionary = auto_dict::AutoDictionary::default();
        let manual = std::collections::HashSet::new();
        let lookup = |text: &str| match text {
            "雨" => Some("アメ".to_string()),
            "飴" => Some("アメ".to_string()),
            _ => None,
        };

        for attempt in 0..2 {
            let pasted = "今日は雨です";
            window.set_text(pasted);
            let mut session = CorrectionSession::new(pasted);
            let now = Instant::now();
            let FieldRead::Text(baseline) = client.read_handle_text(window.edit) else {
                panic!("ベースラインを読めない");
            };
            assert_eq!(
                session.feed(baseline, now + Duration::from_millis(attempt * 20)),
                SessionStep::Waiting
            );
            window.set_text("今日は飴です");
            let FieldRead::Text(edited) = client.read_handle_text(window.edit) else {
                panic!("編集後を読めない");
            };
            assert_eq!(
                session.feed(
                    edited.clone(),
                    now + Duration::from_millis(100 + attempt * 20)
                ),
                SessionStep::Pending
            );
            let step = session.feed(
                edited,
                now + Duration::from_millis(100 + attempt * 20) + auto_dict::STABILIZE_DELAY,
            );
            let SessionStep::Finished(Some(pair)) = step else {
                panic!("編集が確定しない: {step:?}");
            };
            assert_eq!(pair.from, "雨");
            assert_eq!(pair.to, "飴");
            assert!(auto_dict::is_misconversion(&pair, lookup));
            dictionary.observe(&pair.from, &pair.to, &manual);
        }
        assert_eq!(dictionary.entries().len(), 1);
        assert_eq!(dictionary.entries()[0].from, "雨");
    }

    #[test]
    fn real_uia_password_edit_never_yields_session_baseline() {
        let window = TestEditWindow::spawn(true, "secret-password");
        let client = UiaClient::new().expect("実 UIA を初期化できない");
        let mut session = CorrectionSession::new("secret-password");
        let FieldRead::Skip(SkipReason::Password) = client.read_handle_text(window.edit) else {
            panic!("パスワード欄が拒否されなかった");
        };
        assert!(!session.has_baseline());
        assert_eq!(
            session.feed(String::new(), Instant::now()),
            SessionStep::Waiting
        );
    }
}
