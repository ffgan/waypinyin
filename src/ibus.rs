//! IBus adapter. It turns a [`crate::session::Effect`] into bus signals and
//! presents the clipboard history for the currently focused input context.

use crate::clipboard::{self, History};
use crate::lexicon::Lexicon;
use crate::session::{
    page_digit, Effect, Session, UserDict, View, CONTROL_MASK, KEY_DOWN, KEY_ESCAPE, KEY_KP_ENTER,
    KEY_PAGE_DOWN, KEY_PAGE_UP, KEY_RETURN, KEY_UP, MOD1_MASK, RELEASE_MASK, SUPER_MASK,
};
use compio::runtime::JoinHandle;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{Array, Dict, OwnedObjectPath, Signature, StructureBuilder, Value as Variant};
use zbus::{connection::Builder, fdo, interface, Connection};

fn empty_dict() -> Dict<'static, 'static> {
    Dict::new(&Signature::Str, &Signature::Variant)
}

fn empty_variants() -> Array<'static> {
    Array::new(&Signature::Variant)
}

fn shared_attrs() -> Variant<'static> {
    static ATTRS: OnceLock<Variant<'static>> = OnceLock::new();
    ATTRS
        .get_or_init(|| {
            let attrs = StructureBuilder::new()
                .append_field(Variant::from("IBusAttrList"))
                .append_field(Variant::Dict(empty_dict()))
                .append_field(Variant::Array(empty_variants()))
                .build()
                .expect("attr list");
            Variant::Structure(attrs)
        })
        .clone()
}

fn surrounding_string<'a>(text: &'a Variant<'_>) -> Option<&'a str> {
    let Variant::Structure(fields) = text else {
        return None;
    };
    if fields
        .fields()
        .first()
        .and_then(|v| <&str>::try_from(v).ok())
        != Some("IBusText")
    {
        return None;
    }
    fields
        .fields()
        .get(2)
        .and_then(|v| <&str>::try_from(v).ok())
}

fn ibus_text(text: &str) -> Variant<'static> {
    Variant::Structure(
        StructureBuilder::new()
            .append_field(Variant::from("IBusText"))
            .append_field(Variant::Dict(empty_dict()))
            .append_field(Variant::from(text.to_owned()))
            .append_field(Variant::Value(Box::new(shared_attrs())))
            .build()
            .expect("ibus text"),
    )
}

fn shared_label(index: usize) -> Variant<'static> {
    static LABELS: OnceLock<Vec<Variant<'static>>> = OnceLock::new();
    let labels = LABELS.get_or_init(|| (1..=9).map(|n| ibus_text(&n.to_string())).collect());
    labels
        .get(index.saturating_sub(1))
        .cloned()
        .unwrap_or_else(|| ibus_text(&index.to_string()))
}

/// `(page start, cursor within the page, words on the page)`.
fn page_window(view: &View) -> (usize, u32, &[String]) {
    if view.candidates.is_empty() || view.page_size == 0 {
        return (0, 0, &[]);
    }
    let start = (view.cursor / view.page_size) * view.page_size;
    let start = start.min(view.candidates.len());
    let end = (start + view.page_size).min(view.candidates.len());
    let cursor = view
        .cursor
        .saturating_sub(start)
        .min(end.saturating_sub(start));
    (start, cursor as u32, &view.candidates[start..end])
}

fn ibus_lookup(view: &View) -> Variant<'static> {
    let (_start, cursor, page) = page_window(view);
    let mut candidates = Array::new(&Signature::Variant);
    for word in page {
        candidates
            .append(Variant::Value(Box::new(ibus_text(word))))
            .expect("candidate variant");
    }
    let mut labels = Array::new(&Signature::Variant);
    for n in 1..=view.page_size {
        labels
            .append(Variant::Value(Box::new(shared_label(n))))
            .expect("label variant");
    }
    Variant::Structure(
        StructureBuilder::new()
            .append_field(Variant::from("IBusLookupTable"))
            .append_field(Variant::Dict(empty_dict()))
            .append_field(Variant::from(view.page_size as u32))
            .append_field(Variant::from(cursor))
            .append_field(Variant::from(true))
            .append_field(Variant::from(false))
            .append_field(Variant::from(0i32))
            .append_field(Variant::Array(candidates))
            .append_field(Variant::Array(labels))
            .build()
            .expect("lookup table"),
    )
}

#[derive(Debug, PartialEq, Eq)]
struct Preedit {
    text: String,
    caret: u32,
}

#[derive(Debug, PartialEq, Eq)]
struct Lookup {
    candidates: Vec<String>,
    cursor: u32,
    visible: bool,
    page_size: usize,
}

impl Lookup {
    fn matches(&self, view: &View) -> bool {
        let (_, cursor, page) = page_window(view);
        self.visible == view.show_lookup
            && self.cursor == cursor
            && self.page_size == view.page_size
            && self.candidates.iter().eq(page)
    }
}

/// Draw `ni'hao` when the highlighted reading spells the consumed letters.
/// The caret stays on the same raw letter the user is editing.
fn displayed_preedit(view: &View) -> (String, u32) {
    let span = view.spans.get(view.cursor).copied().unwrap_or(0);
    let raw_caret = view.caret.min(view.preedit.len());
    let aligned = span > 0
        && view.preedit.as_bytes().get(..span).is_some_and(|typed| {
            view.reading
                .bytes()
                .filter(|&b| b != b'\'')
                .eq(typed.iter().copied())
        });
    if !aligned {
        return (view.preedit.clone(), raw_caret as u32);
    }
    let mut shown = String::with_capacity(view.reading.len() + view.preedit.len() - span);
    shown.push_str(&view.reading);
    shown.push_str(&view.preedit[span..]);
    let cursor = if raw_caret <= span {
        display_caret(&view.reading, raw_caret)
    } else {
        view.reading.chars().count() + (raw_caret - span)
    };
    (shown, cursor as u32)
}

fn display_caret(reading: &str, raw_caret: usize) -> usize {
    let mut chars = reading.chars().peekable();
    let mut raw = 0usize;
    let mut index = 0usize;
    while let Some(ch) = chars.next() {
        index += 1;
        if ch == '\'' {
            continue;
        }
        if raw == raw_caret {
            return index - 1;
        }
        raw += 1;
        if raw == raw_caret {
            return index + usize::from(chars.peek() == Some(&'\''));
        }
    }
    index
}

struct Factory {
    lexicon: Arc<Lexicon>,
    next_id: AtomicU64,
}

#[derive(Default)]
enum Clipboard {
    #[default]
    Closed,
    Loading(JoinHandle<()>),
    Open(History),
}

struct Engine {
    session: Session,
    clipboard: Clipboard,
    capabilities: u32,
    focused: bool,
    content_type: (u32, u32),
    shown_preedit: Option<Preedit>,
    shown_lookup: Option<Lookup>,
    latency: Option<crate::latency::Latency>,
    /// Absolute index of the first candidate in the published page.
    page_at: usize,
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.close_clipboard();
    }
}

/// IBus destroys an engine through its base Service interface, not Engine.
/// Removing both interfaces releases the session's watches and learning file.
struct EngineService {
    path: OwnedObjectPath,
}

#[interface(name = "org.freedesktop.IBus.Service")]
impl EngineService {
    async fn destroy(&self, #[zbus(connection)] conn: &Connection) -> fdo::Result<()> {
        conn.object_server()
            .remove::<Engine, _>(self.path.clone())
            .await
            .map_err(|err| fdo::Error::Failed(err.to_string()))?;
        conn.object_server()
            .remove::<Self, _>(self.path.clone())
            .await
            .map_err(|err| fdo::Error::Failed(err.to_string()))?;
        Ok(())
    }
}

#[interface(name = "org.freedesktop.IBus.Factory")]
impl Factory {
    async fn create_engine(
        &self,
        #[zbus(connection)] conn: &Connection,
        name: &str,
    ) -> fdo::Result<OwnedObjectPath> {
        if name != "waypinyin" {
            return Err(fdo::Error::Failed(format!("unknown engine {name}")));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let path = OwnedObjectPath::try_from(format!("/org/freedesktop/IBus/Engine/{id}"))
            .map_err(|err| fdo::Error::Failed(err.to_string()))?;
        let engine = Engine {
            session: Session::with_user(Arc::clone(&self.lexicon), UserDict::load()),
            clipboard: Clipboard::Closed,
            capabilities: 0,
            focused: false,
            content_type: (0, 0),
            shown_preedit: None,
            shown_lookup: None,
            latency: crate::latency::Latency::from_env(),
            page_at: 0,
        };
        conn.object_server()
            .at(path.clone(), engine)
            .await
            .map_err(|err| fdo::Error::Failed(err.to_string()))?;
        if let Err(err) = conn
            .object_server()
            .at(path.clone(), EngineService { path: path.clone() })
            .await
        {
            let _ = conn.object_server().remove::<Engine, _>(path).await;
            return Err(fdo::Error::Failed(err.to_string()));
        }
        eprintln!("waypinyin: engine {path}");
        Ok(path)
    }
}

#[interface(name = "org.freedesktop.IBus.Engine")]
impl Engine {
    async fn process_key_event(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        keyval: u32,
        _keycode: u32,
        state: u32,
    ) -> fdo::Result<bool> {
        let started = self.latency.as_ref().map(|_| std::time::Instant::now());
        let was_surrounding = self.active_surrounding_text();
        if let Some(handled) = self.clipboard_key(&emitter, keyval, state).await? {
            return Ok(handled);
        }
        let effect = self.session.handle(keyval, state);
        if !was_surrounding && self.active_surrounding_text() {
            Self::require_surrounding_text(&emitter)
                .await
                .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        }
        let handled = started.map(|t| t.elapsed());
        let result = self.present(&emitter, effect).await;
        if let (Some(latency), Some(started), Some(handled)) = (&mut self.latency, started, handled)
        {
            latency.record(handled, started.elapsed());
        }
        result
    }

    async fn set_cursor_location(&mut self, _x: i32, _y: i32, _w: i32, _h: i32) {}

    async fn process_hand_writing_event(&mut self, _coordinates: Vec<f64>) {}

    async fn cancel_hand_writing(&mut self, _n_strokes: u32) {}

    async fn set_capabilities(
        &mut self,
        caps: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.capabilities = caps;
        if caps & (1 << 5) == 0 {
            self.session.clear_ranking_context();
        } else if self.session.surrounding_enabled() {
            Self::require_surrounding_text(&emitter)
                .await
                .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        }
        Ok(())
    }

    async fn property_activate(&mut self, _name: &str, _state: u32) {}

    async fn property_show(&mut self, _name: &str) {}

    async fn property_hide(&mut self, _name: &str) {}

    async fn candidate_clicked(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        index: u32,
        _button: u32,
        state: u32,
    ) -> fdo::Result<()> {
        if matches!(self.clipboard, Clipboard::Open(_)) {
            return self.commit_clipboard(&emitter, Some(index as usize)).await;
        }
        let effect = self.session.pick(self.page_at + index as usize);
        if let effect @ Effect::Commit { .. } = effect {
            self.show(&emitter, effect).await?;
        }
        let _ = state;
        Ok(())
    }

    async fn focus_in(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.dismiss_clipboard(&emitter).await?;
        self.session.clear_ranking_context();
        self.focused = true;
        self.session.preload();
        if self.active_surrounding_text() {
            Self::require_surrounding_text(&emitter)
                .await
                .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        }
        Ok(())
    }

    async fn focus_in_id(
        &mut self,
        _object_path: &str,
        _client: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.focus_in(emitter).await
    }

    async fn focus_out(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.focused = false;
        self.close_clipboard();
        let effect = self.session.commit_preedit();
        self.session.clear_ranking_context();
        self.show(&emitter, effect).await
    }

    async fn focus_out_id(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        _object_path: &str,
    ) -> fdo::Result<()> {
        self.focus_out(emitter).await
    }

    async fn reset(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.close_clipboard();
        let effect = self.session.reset();
        self.show(&emitter, effect).await
    }

    async fn enable(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if self.session.surrounding_enabled() {
            Self::require_surrounding_text(&emitter)
                .await
                .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        }
        Ok(())
    }

    async fn disable(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.close_clipboard();
        let effect = self.session.reset();
        self.show(&emitter, effect).await
    }

    async fn page_up(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.page_candidates(&emitter, -1).await
    }

    async fn page_down(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.page_candidates(&emitter, 1).await
    }

    async fn cursor_up(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.page_candidates(&emitter, -1).await
    }

    async fn cursor_down(
        &mut self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.page_candidates(&emitter, 1).await
    }

    async fn set_surrounding_text(
        &mut self,
        text: Variant<'_>,
        cursor_pos: u32,
        anchor_pos: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if !self.active_surrounding_text() {
            if !self.focused || !self.session.learning_enabled() {
                self.session.clear_ranking_context();
            }
        } else if let Some(text) = surrounding_string(&text) {
            self.session
                .set_surrounding_text(text, cursor_pos, anchor_pos);
        } else {
            self.session.clear_ranking_context();
        }
        if self.focused && !matches!(self.clipboard, Clipboard::Open(_)) {
            let view = self.session.view();
            self.show(&emitter, Effect::Update(view)).await?;
        }
        Ok(())
    }

    async fn panel_extension_received(&mut self, _event: Variant<'_>) {}

    async fn panel_extension_register_keys(&mut self, _data: Variant<'_>) {}

    #[zbus(property)]
    fn focus_id(&self) -> bool {
        self.focused
    }

    #[zbus(property)]
    fn active_surrounding_text(&self) -> bool {
        self.focused && self.capabilities & (1 << 5) != 0 && self.session.surrounding_enabled()
    }

    #[zbus(property)]
    fn content_type(&self) -> (u32, u32) {
        self.content_type
    }

    #[zbus(property)]
    async fn set_content_type(
        &mut self,
        content_type: (u32, u32),
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        let was_surrounding = self.active_surrounding_text();
        self.apply_content_type(content_type);
        if !was_surrounding && self.active_surrounding_text() {
            Self::require_surrounding_text(&emitter)
                .await
                .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        }
        if self.focused && !matches!(self.clipboard, Clipboard::Open(_)) {
            let view = self.session.view();
            self.show(&emitter, Effect::Update(view)).await?;
        }
        Ok(())
    }

    #[zbus(signal)]
    async fn require_surrounding_text(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn commit_text(emitter: &SignalEmitter<'_>, text: Variant<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn update_preedit_text(
        emitter: &SignalEmitter<'_>,
        text: Variant<'_>,
        cursor_pos: u32,
        visible: bool,
        mode: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn update_lookup_table(
        emitter: &SignalEmitter<'_>,
        table: Variant<'_>,
        visible: bool,
    ) -> zbus::Result<()>;
}

impl Engine {
    fn apply_content_type(&mut self, content_type: (u32, u32)) {
        self.content_type = content_type;
        // IBusInputPurpose PASSWORD=8/PIN=9; PRIVATE=1<<11, HIDDEN_TEXT=1<<12.
        let private =
            matches!(content_type.0, 8 | 9) || content_type.1 & ((1 << 11) | (1 << 12)) != 0;
        self.session.set_learning_enabled(!private);
        if private {
            self.close_clipboard();
        }
    }

    fn close_clipboard(&mut self) -> bool {
        match std::mem::take(&mut self.clipboard) {
            // Dropping the handle cancels the load before it can publish.
            Clipboard::Loading(task) => drop(task),
            Clipboard::Open(_) => return true,
            Clipboard::Closed => (),
        }
        false
    }

    async fn dismiss_clipboard(&mut self, emitter: &SignalEmitter<'_>) -> fdo::Result<()> {
        if self.close_clipboard() {
            let view = self.session.view();
            self.publish(emitter, &view).await?;
        }
        Ok(())
    }

    fn request_clipboard(&mut self, emitter: &SignalEmitter<'_>, letter: char) {
        let conn = emitter.connection().clone();
        let path = emitter.path().to_owned();
        self.clipboard = Clipboard::Loading(compio::runtime::spawn(async move {
            let text = clipboard::recent_text().await;
            let Ok(interface) = conn.object_server().interface::<_, Engine>(path).await else {
                return;
            };
            let mut engine = interface.get_mut().await;
            // The engine lock serializes this with key, focus and privacy changes.
            // Closing while the read is pending drops the handle and cancels this task.
            engine.clipboard = Clipboard::Closed;
            if !text.is_empty()
                && engine.focused
                && engine.session.clipboard_shortcut() == Some(letter)
            {
                let history = History::new(text);
                if engine
                    .publish(interface.signal_emitter(), &history.view)
                    .await
                    .is_ok()
                {
                    engine.clipboard = Clipboard::Open(history);
                }
            }
        }));
    }

    async fn clipboard_key(
        &mut self,
        emitter: &SignalEmitter<'_>,
        keyval: u32,
        state: u32,
    ) -> fdo::Result<Option<bool>> {
        // Ignore lock bits such as Caps Lock and Num Lock.
        const MODIFIERS: u32 = 1 | CONTROL_MASK | MOD1_MASK | SUPER_MASK | (1 << 27) | (1 << 28);
        if state & RELEASE_MASK != 0 || matches!(keyval, 0xffe1..=0xffee | 0xfe03 | 0xfe11) {
            return Ok(None);
        }
        let modifiers = state & MODIFIERS;
        if self.focused && modifiers == (CONTROL_MASK | MOD1_MASK) {
            if let Some(letter) = char::from_u32(keyval)
                .filter(char::is_ascii_alphabetic)
                .map(|letter| letter.to_ascii_lowercase())
                .filter(|letter| self.session.clipboard_shortcut() == Some(*letter))
            {
                if matches!(self.clipboard, Clipboard::Closed) {
                    self.request_clipboard(emitter, letter);
                } else {
                    self.dismiss_clipboard(emitter).await?;
                }
                return Ok(Some(true));
            }
        }
        if matches!(self.clipboard, Clipboard::Closed) {
            return Ok(None);
        }
        if modifiers == 0 && keyval == KEY_ESCAPE {
            self.dismiss_clipboard(emitter).await?;
            return Ok(Some(true));
        }
        match (&mut self.clipboard, modifiers, keyval) {
            (Clipboard::Open(_), 0, KEY_RETURN | KEY_KP_ENTER) => {
                self.commit_clipboard(emitter, None).await?;
            }
            (Clipboard::Open(history), 0, KEY_UP | KEY_DOWN) => {
                history.move_cursor(if keyval == KEY_UP { -1 } else { 1 });
                let view = history.view.clone();
                self.publish(emitter, &view).await?;
            }
            (Clipboard::Open(_), 0, KEY_PAGE_UP | KEY_PAGE_DOWN) => {
                self.page_candidates(emitter, if keyval == KEY_PAGE_UP { -1 } else { 1 })
                    .await?;
            }
            (Clipboard::Open(_), 0, _) if page_digit(keyval).is_some() => {
                self.commit_clipboard(emitter, page_digit(keyval)).await?;
            }
            _ => {
                self.dismiss_clipboard(emitter).await?;
                return Ok(None);
            }
        }
        Ok(Some(true))
    }

    async fn page_candidates(
        &mut self,
        emitter: &SignalEmitter<'_>,
        direction: isize,
    ) -> fdo::Result<()> {
        if let Clipboard::Open(history) = &mut self.clipboard {
            history.page(direction);
            let view = history.view.clone();
            self.publish(emitter, &view).await
        } else {
            let effect = self.session.page(direction);
            self.show(emitter, effect).await
        }
    }

    async fn commit_clipboard(
        &mut self,
        emitter: &SignalEmitter<'_>,
        slot: Option<usize>,
    ) -> fdo::Result<()> {
        let Clipboard::Open(history) = &self.clipboard else {
            return Ok(());
        };
        let Some(text) = history.selected(slot) else {
            return Ok(());
        };
        self.close_clipboard();
        self.session.clear();
        let next = self.session.view();
        self.show(emitter, Effect::Commit { text, next }).await
    }
    async fn publish(&mut self, emitter: &SignalEmitter<'_>, view: &View) -> fdo::Result<()> {
        let (start, cursor, page) = page_window(view);
        let (text, caret) = displayed_preedit(view);
        let preedit = Preedit { text, caret };
        if self.shown_preedit.as_ref() != Some(&preedit) {
            Self::update_preedit_text(
                emitter,
                ibus_text(&preedit.text),
                preedit.caret,
                !preedit.text.is_empty(),
                0,
            )
            .await
            .map_err(|err| fdo::Error::Failed(err.to_string()))?;
            self.shown_preedit = Some(preedit);
        }
        if !self.shown_lookup.as_ref().is_some_and(|s| s.matches(view)) {
            Self::update_lookup_table(emitter, ibus_lookup(view), view.show_lookup)
                .await
                .map_err(|err| fdo::Error::Failed(err.to_string()))?;
            self.shown_lookup = Some(Lookup {
                candidates: page.to_vec(),
                cursor,
                visible: view.show_lookup,
                page_size: view.page_size,
            });
        }
        // The absolute page offset is local click state, not part of the wire
        // lookup table. Update it even when two pages have identical contents.
        self.page_at = start;
        Ok(())
    }

    /// Apply one session result. A commit carries the text and the preedit
    /// that remains, so this method does not look at the session.
    async fn present(&mut self, emitter: &SignalEmitter<'_>, effect: Effect) -> fdo::Result<bool> {
        match effect {
            Effect::Ignore => Ok(false),
            Effect::Forward(view) => {
                self.publish(emitter, &view).await?;
                Ok(false)
            }
            Effect::Update(view) => {
                self.publish(emitter, &view).await?;
                Ok(true)
            }
            Effect::Commit { text, next } => {
                Self::commit_text(emitter, ibus_text(&text))
                    .await
                    .map_err(|err| fdo::Error::Failed(err.to_string()))?;
                self.publish(emitter, &next).await?;
                Ok(true)
            }
        }
    }

    async fn show(&mut self, emitter: &SignalEmitter<'_>, effect: Effect) -> fdo::Result<()> {
        self.present(emitter, effect).await.map(|_| ())
    }
}

/// Keep the zbus executor on this compio thread.
///
/// Interface methods then run here, so a clipboard load can spawn a compio task
/// and use compio timers. zbus 5.19 has no compio socket backend; the connection
/// still waits on the async-io reactor.
fn drive(connection: &Connection) {
    let executor = connection.executor().clone();
    compio::runtime::spawn(async move {
        loop {
            executor.tick().await;
        }
    })
    .detach();
}

pub(crate) async fn serve() -> zbus::Result<()> {
    let Some(address) = ibus_address() else {
        eprintln!("waypinyin: IBUS_ADDRESS is not set; this program is started by ibus-daemon");
        std::process::exit(1);
    };
    let lexicon = Arc::new(Lexicon::load());
    if let Some(preloader) = crate::preload::Preloader::shared(lexicon.clone()) {
        preloader.request(
            "",
            0,
            crate::InputPreferences::load(),
            None,
            [0; 5],
            Arc::from([]),
        );
    }
    let factory = Factory {
        lexicon,
        next_id: AtomicU64::new(1),
    };
    let conn = Builder::address(address.as_str())?
        .internal_executor(false)
        .name("org.freedesktop.IBus.Waypinyin")?
        .serve_at("/org/freedesktop/IBus/Factory", factory)?
        .build()
        .await?;
    drive(&conn);
    let _conn = conn;
    eprintln!("waypinyin: registered org.freedesktop.IBus.Waypinyin");
    std::future::pending::<()>().await;
    Ok(())
}

fn ibus_address() -> Option<String> {
    if let Ok(addr) = std::env::var("IBUS_ADDRESS") {
        if !addr.is_empty() {
            return Some(addr);
        }
    }
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(addr) = arg.strip_prefix("--address=") {
            return Some(addr.to_string());
        }
        if arg == "--address" {
            return args.next();
        }
    }
    address_from_file()
}

/// Same lookup as `ibus_get_address`: the daemon spawns engines without
/// `IBUS_ADDRESS`, and they read `~/.config/ibus/bus/<machine>-unix-<display>`.
fn address_from_file() -> Option<String> {
    let path = std::env::var("IBUS_ADDRESS_FILE")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(socket_path);
    let text = std::fs::read_to_string(path).ok()?;
    let mut address = None;
    let mut pid = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("IBUS_ADDRESS=") {
            if !value.is_empty() {
                address = Some(value.to_string());
            }
        } else if let Some(value) = line.strip_prefix("IBUS_DAEMON_PID=") {
            pid = value.trim().parse::<i32>().ok();
        }
    }
    let pid = pid?;
    if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
        return None;
    }
    address
}

fn socket_path() -> String {
    let config = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            format!("{home}/.config")
        });
    let (hostname, display) = display_parts();
    format!("{config}/ibus/bus/{}-{hostname}-{display}", machine_id())
}

fn machine_id() -> String {
    for path in ["/var/lib/dbus/machine-id", "/etc/machine-id"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            let id = text.trim();
            if !id.is_empty() {
                return id.to_string();
            }
        }
    }
    "machine-id".into()
}

fn display_parts() -> (String, String) {
    if let Ok(display) = std::env::var("WAYLAND_DISPLAY") {
        if !display.is_empty() {
            return ("unix".into(), display);
        }
    }
    let display = std::env::var("DISPLAY").unwrap_or_default();
    let Some((host, rest)) = display.split_once(':') else {
        return ("unix".into(), "0".into());
    };
    let number = rest.split('.').next().unwrap_or("0");
    let hostname = if host.is_empty() { "unix" } else { host };
    (hostname.to_string(), number.to_string())
}

#[cfg(test)]
mod sig_tests {
    use super::*;

    #[test]
    fn password_pin_private_and_hidden_content_types_disable_learning() {
        let mut engine = Engine {
            capabilities: 0,
            clipboard: Clipboard::Closed,
            session: Session::with_preferences(
                Arc::new(Lexicon::load()),
                UserDict::default(),
                Default::default(),
            ),
            focused: false,
            content_type: (0, 0),
            shown_preedit: None,
            shown_lookup: None,
            latency: crate::latency::Latency::from_env(),
            page_at: 0,
        };
        for content in [(8, 0), (9, 0), (0, 1 << 11), (0, 1 << 12)] {
            engine.apply_content_type(content);
            assert_eq!(engine.content_type(), content);
            assert!(!engine.session.learning_enabled());
            engine.apply_content_type((0, 0));
            assert!(engine.session.learning_enabled());
        }
    }

    #[test]
    fn text_and_lookup_signatures() {
        assert_eq!(
            ibus_text("\u{4f60}\u{597d}").value_signature().to_string(),
            "(sa{sv}sv)"
        );
        let view = View {
            preedit: "ni".into(),
            candidates: vec!["\u{4f60}".into()],
            spans: vec![2],
            cursor: 0,
            caret: 2,
            reading: String::new(),
            page_size: 7,
            show_lookup: true,
        };
        assert_eq!(
            ibus_lookup(&view).value_signature().to_string(),
            "(sa{sv}uubbiavav)"
        );
    }

    #[test]
    fn lookup_window_is_the_current_page() {
        let view = View {
            preedit: "nihao".into(),
            candidates: (0..12).map(|n| format!("c{n}")).collect(),
            spans: vec![5; 12],
            cursor: 7,
            caret: 5,
            reading: String::new(),
            page_size: 5,
            show_lookup: true,
        };
        let (start, cursor, page) = page_window(&view);
        assert_eq!(start, 5);
        assert_eq!(cursor, 2);
        assert_eq!(
            page.iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["c5", "c6", "c7", "c8", "c9"]
        );
        let shown = Lookup {
            candidates: page.to_vec(),
            cursor,
            visible: true,
            page_size: view.page_size,
        };
        assert!(shown.matches(&view));
        let mut moved = view.clone();
        moved.cursor = 8;
        assert!(!shown.matches(&moved));
        moved = view.clone();
        moved.page_size = 7;
        assert!(!shown.matches(&moved));
    }

    #[test]
    fn segmented_preedit_keeps_the_caret_on_the_raw_letter() {
        let view = View {
            preedit: "nihao".into(),
            candidates: vec!["你好".into()],
            spans: vec![5],
            cursor: 0,
            caret: 2,
            reading: "ni'hao".into(),
            page_size: 5,
            show_lookup: true,
        };
        let (text, caret) = displayed_preedit(&view);
        assert_eq!(text, "ni'hao");
        assert_eq!(caret, 3);
    }
}
