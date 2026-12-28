//! Local print identity is opt-in. Customer-specific text and charts live
//! only in an explicitly prepared copy of a single immutable snapshot.
use super::*;
use eframe::icon_data::IconDataExt;
use instruments::Series;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::Read as _;

const MAX_LOGO: usize = 2_500_000;
const MAX_PIXELS: u32 = 524_288;

#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
struct Shop {
    enabled: bool,
    name: String,
    contact: String,
    logo: Vec<u8>,
}

// Logos are always re-encoded from decoded pixels. Paths and image metadata
// never enter a report, and an edited configuration cannot supply HTML or SVG.
fn png(bytes: &[u8]) -> Result<egui::IconData, String> {
    if bytes.len() < 33
        || bytes.len() > MAX_LOGO
        || &bytes[..16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"
    {
        return Err("Choose a PNG up to 2.5 MB.".into());
    }
    let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    if !(1..=2048).contains(&w) || !(1..=2048).contains(&h) || w * h > MAX_PIXELS {
        return Err("Use a smaller logo, for example 1024 × 512 pixels or less.".into());
    }
    let icon =
        eframe::icon_data::from_png_bytes(bytes).map_err(|_| "The PNG could not be decoded.")?;
    if (icon.width, icon.height) != (w, h) {
        return Err("The decoded logo size is inconsistent.".into());
    }
    Ok(icon)
}

fn logo_from_file(path: &Path) -> Result<Vec<u8>, String> {
    let mut bytes = vec![];
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_LOGO as u64 + 1).read_to_end(&mut bytes))
        .map_err(|_| "Cannot read the selected PNG.")?;
    png(&bytes)?.to_png_bytes()
}

fn data64(bytes: &[u8]) -> String {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or_default();
        let c = chunk.get(2).copied().unwrap_or_default();
        out.push(ABC[usize::from(a >> 2)] as char);
        out.push(ABC[usize::from((a & 3) << 4 | b >> 4)] as char);
        out.push(if chunk.len() > 1 {
            ABC[usize::from((b & 15) << 2 | c >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ABC[usize::from(c & 63)] as char
        } else {
            '='
        });
    }
    out
}

fn text_ok(s: &str, limit: usize, multiple: bool) -> bool {
    s.chars().count() <= limit
        && !s
            .chars()
            .any(|c| c.is_control() && !(multiple && matches!(c, '\r' | '\n' | '\t')))
}

impl Shop {
    fn path(root: &Path) -> PathBuf {
        root.join("report-design.json")
    }
    fn checked(self) -> Result<Self, String> {
        if !text_ok(&self.name, 100, false)
            || !text_ok(&self.contact, 350, true)
            || self.enabled && self.name.trim().is_empty()
        {
            return Err("Enter a shop name and check the contact details.".into());
        }
        if !self.logo.is_empty() {
            png(&self.logo)?;
        }
        Ok(self)
    }
    fn read(root: &Path) -> Result<Self, String> {
        let path = Self::path(root);
        match path.metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Ok(meta) if meta.len() <= 11_000_000 => {}
            _ => return Err("Shop settings are unreadable or too large.".into()),
        }
        read_json::<Self>(&path)
            .map_err(|_| "Cannot read the saved report header.")?
            .checked()
    }
    fn save(&self, root: &Path, previous: &Self) -> Result<(), String> {
        self.clone().checked()?;
        std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
        let _guard = lock_file(&root.join("report-design.lock"))
            .map_err(|_| "Report settings are in use.")?;
        if Self::read(root)? != *previous {
            return Err(
                "The report header changed in another window. Reload before editing.".into(),
            );
        }
        save_json(&Self::path(root), self)
    }
    fn apply<'a>(&self, html: &'a str) -> Cow<'a, str> {
        if !self.enabled {
            return Cow::Borrowed(html);
        }
        let Some((top, rest)) = html.split_once("</button>") else {
            return Cow::Borrowed(html);
        };
        let mut out = String::with_capacity(html.len() + 500);
        out.push_str(top);
        out.push_str(r#"</button><div style="display:flex;align-items:center;gap:20px;margin:12px 0;break-inside:avoid">"#);
        if !self.logo.is_empty()
            && let Ok(clean) = png(&self.logo).and_then(|img| img.to_png_bytes())
        {
            let _ = write!(
                out,
                r#"<img alt="Shop logo" style="max-width:155px;max-height:66px;object-fit:contain" src="data:image/png;base64,{}">"#,
                data64(&clean)
            );
        }
        let _ = write!(
            out,
            r#"<div><strong style="font-size:1.44em">{}</strong><div class="note" style="font-size:.92em;color:#554a43">{}</div></div></div>"#,
            html_escape(self.name.trim()),
            html_escape(self.contact.trim())
        );
        out.push_str(rest);
        Cow::Owned(out)
    }
}

#[derive(Default)]
pub(super) struct Branding {
    original: Option<Shop>,
    edit: Shop,
    preview: Option<egui::TextureHandle>,
    #[cfg(not(windows))]
    path: String,
    issue: String,
    loaded: bool,
    draft: Option<CopyDraft>,
    output: Option<PathBuf>,
}

impl Branding {
    pub(super) fn reset(&mut self) {
        self.draft = None;
        self.output = None;
    }
    fn reload(&mut self, root: &Path) {
        self.loaded = true;
        self.preview = None;
        match Shop::read(root) {
            Ok(s) => {
                self.edit = s.clone();
                self.original = Some(s);
                self.issue.clear();
            }
            Err(e) => {
                self.original = None;
                self.issue = e;
            }
        }
    }
    fn edit_header(&mut self, ui: &mut Ui, root: &Path) {
        if !self.loaded {
            self.reload(root);
        }
        let dirty = self.original.as_ref() != Some(&self.edit);
        egui::CollapsingHeader::new("Shop header").default_open(!self.edit.enabled).show(ui,|ui|{
            caption(ui,"Applies to new reports for all profiles on this PC. Existing files stay unchanged.");
            ui.checkbox(&mut self.edit.enabled,"Add shop details to printed reports");
            ui.add(egui::TextEdit::singleline(&mut self.edit.name).char_limit(100).desired_width(510.).hint_text("Shop name"));
            ui.add(egui::TextEdit::multiline(&mut self.edit.contact).char_limit(350).desired_rows(2).desired_width(510.).hint_text("Address, phone or email"));
            ui.horizontal_wrapped(|ui|{
                #[cfg(not(windows))]
                ui.add(egui::TextEdit::singleline(&mut self.path).hint_text("Local PNG path"));
                if ui.button("Choose PNG logo…").clicked(){
                    #[cfg(windows)]
                    let choice=file_picker::pick(root,"PNG logo (*.png)\0*.png\0\0","png",None);
                    #[cfg(not(windows))]
                    let choice:Result<Option<PathBuf>,String>=Ok(Some(PathBuf::from(self.path.trim())));
                    match choice.and_then(|path|path.as_deref().map(logo_from_file).transpose()){
                        Ok(Some(bytes))=>{self.edit.logo=bytes;self.preview=None;self.issue.clear();}
                        Ok(None)=>{}
                        Err(e)=>self.issue=e,
                    }
                }
                if !self.edit.logo.is_empty(){
                    if ui.button("Remove logo").clicked(){self.edit.logo.clear();self.preview=None;}
                    if self.preview.is_none()&&let Ok(img)=png(&self.edit.logo){
                        self.preview=Some(ui.ctx().load_texture("shop logo",egui::ColorImage::from_rgba_unmultiplied([img.width as usize,img.height as usize],&img.rgba),egui::TextureOptions::LINEAR));
                    }
                    if let Some(t)=&self.preview{
                        let size=t.size_vec2();
                        ui.image((t.id(),size*(140./size.x).min(54./size.y)));
                    }
                }
            });
            ui.horizontal_wrapped(|ui|{
                if ui.add_enabled(self.original.is_some(),egui::Button::new("Save header")).clicked()
                    && let Some(old)=&self.original {
                    match self.edit.save(root,old){
                        Ok(())=>{self.original=Some(self.edit.clone());self.issue.clear();}
                        Err(e)=>self.issue=e
                    }
                }
                if ui.button("Reload saved header").clicked(){self.reload(root);}
            });
        });
        if !self.issue.is_empty() {
            ui.colored_label(AMBER, &self.issue);
        } else if dirty {
            ui.colored_label(
                AMBER,
                "Save or reload the header before creating a customer copy.",
            );
        } else if self.edit.enabled {
            ui.label(format!("Saved header · {}", self.edit.name));
        } else {
            caption(ui, "No shop header on new reports.");
        }
    }
}

// Historical points stay in the chosen snapshot's units. Missing responses and
// long intervals break the trace. No extrapolation or "good" thresholds.
fn chart(s: &Series) -> Option<String> {
    let (low, high) = s.span()?;
    let start = s.points.first()?.at_ms;
    let end = s.points.last()?.at_ms;
    let span = end.checked_sub(start)?;
    if span == 0 || !low.is_finite() || !high.is_finite() || !(high - low).is_finite() {
        return None;
    }
    let mut marks = String::new();
    let mut prev = None;
    let mut count = 0usize;
    for sample in &s.points {
        let Some(n) = sample.value else {
            prev = None;
            continue;
        };
        let x = 8. + 704. * sample.at_ms.checked_sub(start)? as f64 / span as f64;
        let y = if high == low {
            53.
        } else {
            94. - 82. * ((n - low) / (high - low))
        };
        if !x.is_finite() || !y.is_finite() || x > 713. {
            return None;
        }
        if let Some((t, px, py)) = prev
            && sample.at_ms.checked_sub(t)? <= 2000
        {
            let _ = write!(marks, r#"<path d="M{px:.2} {py:.2} L{x:.2} {y:.2}"/>"#);
        }
        let _ = write!(marks, r#"<circle cx="{x:.2}" cy="{y:.2}" r="1.35"/>"#);
        prev = Some((sample.at_ms, x, y));
        count += 1;
    }
    if count < 2 {
        return None;
    }
    let label = html_escape(&s.label);
    Some(format!(
        r##"<section><h3>{label}</h3><p>Range {low:.2} to {high:.2} {} · {count} samples · {:.2} s</p><svg role="img" aria-label="{label}" viewBox="0 0 720 106" width="100%"><rect width="720" height="106" rx="4" fill="#f8f6f3"/><path d="M6 53 H714" stroke="#d0c7bf" stroke-dasharray="4 5"/><g stroke="#925123" stroke-width="1.5" fill="#925123">{marks}</g></svg><div style="display:flex;justify-content:space-between;font-size:.85em"><span>{}</span><span>{}</span></div></section>"##,
        html_escape(&s.unit),
        span as f64 / 1000.,
        recordings::recording_date(start),
        recordings::recording_date(end)
    ))
}

struct CopyDraft {
    source: String,
    body: String,
    advice: String,
    signed: String,
    traces: BTreeMap<String, Series>,
    checked: BTreeSet<String>,
}

impl CopyDraft {
    fn document(&self) -> Result<String, String> {
        if !text_ok(&self.advice, 2500, true) || !text_ok(&self.signed, 100, false) {
            return Err("Check the recommendations and signature.".into());
        }
        let mut appendix = String::new();
        if !self.advice.trim().is_empty() {
            let _ = write!(
                appendix,
                r#"<section><h2>Recommended next steps</h2><p class="note">{}</p></section>"#,
                html_escape(self.advice.trim())
            );
        }
        if !self.checked.is_empty() {
            appendix.push_str("<h2>Recorded sensor readings</h2><p>Historical samples from this session. Each graph has its own scale. Gaps can indicate missing or delayed readings.</p>");
            for key in &self.checked {
                let graph = self
                    .traces
                    .get(key)
                    .and_then(chart)
                    .ok_or("Selected graph is unavailable. Refresh the copy or remove it.")?;
                appendix.push_str(&graph);
            }
        }
        if !self.signed.trim().is_empty() {
            let _ = write!(
                appendix,
                r#"<section style="margin:22px 0 10px;border-top:1px solid #aaa29a;padding-top:12px"><strong>Technician signature</strong><div style="font:italic 1.3em Georgia,serif;padding:5px 0">{}</div></section>"#,
                html_escape(self.signed.trim())
            );
        }
        let index = self
            .body
            .rfind(r#"<p class="scope-note">"#)
            .or_else(|| self.body.rfind("</body>"))
            .ok_or("Invalid report template.")?;
        let mut doc = self.body.clone();
        doc.insert_str(index, &appendix);
        Ok(doc)
    }

    fn editor(&mut self, ui: &mut Ui) {
        ui.strong(&self.source);
        caption(
            ui,
            "Frozen copy. Preparing another copy replaces this draft. Customer copies omit private notes and include only the recommendations and graphs you choose.",
        );
        ui.add(
            egui::TextEdit::multiline(&mut self.advice)
                .char_limit(2500)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("Recommended next steps for the customer"),
        );
        ui.add(
            egui::TextEdit::singleline(&mut self.signed)
                .char_limit(100)
                .desired_width(430.)
                .hint_text("Technician signature · type your name"),
        );
        if self.traces.is_empty() {
            caption(
                ui,
                "Graphs require at least two timed readings from one signal in the current session. Saved scan copies never borrow live readings.",
            );
        } else {
            ui.collapsing(
                format!("Add recorded graphs · {} selected", self.checked.len()),
                |ui| {
                    for (k, s) in &self.traces {
                        let mut selected = self.checked.contains(k);
                        if ui
                            .checkbox(&mut selected, format!("{} · {}", s.label, s.unit))
                            .changed()
                        {
                            if selected {
                                self.checked.insert(k.clone());
                            } else {
                                self.checked.remove(k);
                            }
                        }
                    }
                },
            );
        }
    }
}

impl Workbench {
    // A damaged optional shop configuration must not prevent an ordinary
    // pre-clear report. The separate copy action checks it before writing.
    pub(in crate::scanner) fn shop_report<'a>(&self, html: &'a str) -> Cow<'a, str> {
        Shop::read(&self.root).map_or(Cow::Borrowed(html), |shop| shop.apply(html))
    }
    fn prepare_customer(&self, saved: bool) -> Result<CopyDraft, String> {
        let units = self.unit_preferences();
        let mut notes = scan_notes::Notes::default();
        let source;
        let mut snapshot = if saved {
            let (p, s) = self
                .scan_history
                .selected
                .as_ref()
                .ok_or("Select a saved scan in Scan history.")?;
            if self
                .scan_review
                .as_ref()
                .is_some_and(|r| r.has_unsaved_notes_for(p))
            {
                return Err(scan_notes::UNSAVED_MESSAGE.into());
            }
            notes.work_order = scan_notes::load(p)
                .map_err(|e| format!("Check saved scan notes. {e}"))?
                .work_order;
            source = "Saved scan";
            units.snapshot(s)
        } else {
            if !self.can_export_report() {
                return Err("Wait for the scan to finish or capture readings first.".into());
            }
            if self.vin_conflict || self.air.mixed_identity {
                return Err("Verify vehicle identity before preparing a customer copy.".into());
            }
            if self
                .scan_review
                .as_ref()
                .is_some_and(|r| r.has_unsaved_notes())
            {
                return Err(scan_notes::UNSAVED_MESSAGE.into());
            }
            source = if self.playback.is_some() {
                "Replay at cursor"
            } else {
                "Current session"
            };
            units.snapshot(&self.snapshot())
        };
        let (vin, conflict) = vehicle_vins(snapshot.rows.iter());
        if conflict
            || vin.as_ref().is_some_and(|v| {
                valid_vin(&snapshot.vehicle.vin)
                    && !v.eq_ignore_ascii_case(snapshot.vehicle.vin.trim())
            })
        {
            return Err(
                "Resolve conflicting vehicle identities before creating a customer copy.".into(),
            );
        }
        snapshot.vehicle.notes.clear();
        let mut traces = BTreeMap::new();
        if !saved {
            for (k, s) in self.studio.feed.series(units) {
                if s.source.is_none()
                    || s.points.len() < 2
                    || s.points.last().is_some_and(|p| p.at_ms > snapshot.at_ms)
                    || s.points.first().is_some_and(|p| {
                        snapshot.clear_requested_at_ms.is_some_and(|t| p.at_ms <= t)
                    })
                    || !self.results.rows.contains_key(&k)
                    || s.points
                        .iter()
                        .filter(|p| p.value.is_some())
                        .take(2)
                        .count()
                        < 2
                {
                    continue;
                }
                traces.insert(k, s);
            }
        }
        let body = model::report_with_notes(&snapshot, None, &notes, &|code| {
            self.description_for(&snapshot.vehicle, code)
        });
        let title = format!(
            "{source} · {} · {} · {} · {}{}",
            snapshot.vehicle.label(),
            snapshot.vehicle.registration,
            recordings::recording_date(snapshot.at_ms),
            units.summary(),
            if snapshot.demo { " · Practice" } else { "" }
        );
        Ok(CopyDraft {
            source: title,
            body,
            advice: String::new(),
            signed: String::new(),
            traces,
            checked: BTreeSet::new(),
        })
    }
    fn save_customer(&self) -> Result<PathBuf, String> {
        let b = &self.studio.branding;
        if b.original.as_ref() != Some(&b.edit) || Shop::read(&self.root)? != b.edit {
            return Err("Save or reload the report header first.".into());
        }
        let d = b.draft.as_ref().ok_or("Prepare a customer copy first.")?;
        self.write_report("customer-report", &d.document()?)
            .map_err(|e| format!("Could not save the customer copy. {e}"))
    }
    pub(in crate::scanner) fn branding_page(&mut self, ui: &mut Ui) {
        card(ui, |ui| self.studio.branding.edit_header(ui, &self.root));
        ui.add_space(10.);
        ui.heading("Customer copy");
        caption(
            ui,
            "Choose the results to include. Signature and recommendations apply only to this copy.",
        );
        if let Some((_, s)) = &self.scan_history.selected {
            ui.label(format!(
                "Selected scan · {} · {} · {}",
                s.vehicle.label(),
                s.vehicle.registration,
                recordings::recording_date(s.at_ms)
            ));
        }
        let mut prepare = None;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.can_export_report(),
                    egui::Button::new("Use current results"),
                )
                .clicked()
            {
                prepare = Some(false);
            }
            if ui
                .add_enabled(
                    self.scan_history.selected.is_some(),
                    egui::Button::new("Use selected scan"),
                )
                .clicked()
            {
                prepare = Some(true);
            }
            if ui.button("Scan history").clicked() {
                self.page = Page::ScanHistory;
            }
        });
        if let Some(saved) = prepare {
            self.studio.branding.reset();
            match self.prepare_customer(saved) {
                Ok(d) => self.studio.branding.draft = Some(d),
                Err(e) => self.status = e,
            }
        }
        let b = &mut self.studio.branding;
        if let Some(d) = &mut b.draft {
            ui.add_space(8.);
            card(ui, |ui| d.editor(ui));
            let mut save = false;
            let mut discard = false;
            ui.horizontal_wrapped(|ui| {
                save = action(
                    ui,
                    "Save customer copy",
                    b.original.as_ref() == Some(&b.edit),
                );
                discard = ui.button("Clear draft").clicked();
            });
            if discard {
                b.reset();
            }
            if save {
                match self.save_customer() {
                    Ok(path) => {
                        self.studio.branding.reset();
                        self.studio.branding.output = Some(path.clone());
                        self.report_saved(Ok(path));
                    }
                    Err(e) => self.status = e,
                }
            }
        }
        if let Some(path) = &self.studio.branding.output {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(ACCENT, "Customer report saved");
                if ui.button("Print / Save as PDF").clicked() {
                    views::open_local(path);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{base, offline, render};
    use super::*;
    fn header() -> Shop {
        let logo = egui::IconData {
            width: 2,
            height: 1,
            rgba: vec![225, 45, 99, 255, 100, 60, 120, 230],
        };
        Shop {
            enabled: true,
            name: "A & <B>".into(),
            contact: "<script>malformed</script>\n555 0100".into(),
            logo: logo.to_png_bytes().unwrap(),
        }
    }
    #[test]
    fn ordinary_write_report_uses_only_saved_header_and_local_clean_png() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = offline(tmp.path());
        let html = printable_header("Test") + "</body></html>";
        assert_eq!(app.shop_report(&html), html);
        let mut s = header();
        s.logo.extend_from_slice(b"private trailing text");
        let png_file = tmp.path().join("input.png");
        std::fs::write(&png_file, &s.logo).unwrap();
        s.logo = logo_from_file(&png_file).unwrap();
        assert!(!s.logo.windows(7).any(|b| b == b"private"));
        s.save(tmp.path(), &Shop::default()).unwrap();
        app.studio.branding.reload(tmp.path());
        app.studio.branding.edit.name = "not saved".into();
        let path = app.write_report("normal", &html).unwrap();
        let doc = std::fs::read_to_string(path).unwrap();
        assert_eq!(doc.matches("A &amp; &lt;B&gt;").count(), 1);
        assert!(doc.contains("data:image/png;base64,iVBOR"));
        for no in [
            "<script>",
            "not saved",
            "input.png",
            "https://",
            "Technician signature",
            "Recommended next steps",
        ] {
            assert!(!doc.contains(no));
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(data64(b"hello"), "aGVsbG8=");
        assert_eq!(data64(b"1"), "MQ==");
    }
    #[test]
    fn invalid_or_stale_identity_never_breaks_normal_report_or_clobbers_saved_header() {
        let tmp = tempfile::tempdir().unwrap();
        let (app, _) = offline(tmp.path());
        let mut s = header();
        s.save(tmp.path(), &Shop::default()).unwrap();
        s.name = "stale".into();
        assert!(s.save(tmp.path(), &Shop::default()).is_err());
        assert_eq!(Shop::read(tmp.path()).unwrap().name, header().name);
        s.logo[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(png(&s.logo).is_err());
        assert!(png(b"<svg onload='bad'>").is_err());
        let config = Shop::path(tmp.path());
        std::fs::write(&config, b"{").unwrap();
        let plain = printable_header("Preserved");
        let path = app.write_report("normal", &plain).unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), plain);
        assert_eq!(std::fs::read(config).unwrap(), b"{");
    }
    #[test]
    fn customer_copy_freezes_one_vehicle_and_graph_and_preserves_missing_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, rx) = offline(tmp.path());
        app.live = true;
        app.vehicle.registration = "FIRST-CAR".into();
        app.vehicle.notes = "private job notes".into();
        let now = app.now();
        for i in 1..=3 {
            app.apply_sample(base(i, now - 1000 + i * 250));
        }
        app.studio.branding.reload(tmp.path());
        let mut d = app.prepare_customer(false).unwrap();
        let key = d
            .traces
            .iter()
            .find(|(_, s)| s.request == "0110")
            .unwrap()
            .0
            .to_owned();
        d.checked.insert(key);
        d.advice = "Check <intake> & retest".into();
        d.signed = "T. <Example>".into();
        app.studio.branding.draft = Some(d);
        app.vehicle.registration = "SECOND-CAR".into();
        let path = app.save_customer().unwrap();
        let doc = std::fs::read_to_string(&path).unwrap();
        for yes in [
            "FIRST-CAR",
            "DEMONSTRATION DATA",
            "More checks are needed",
            "Check &lt;intake&gt; &amp; retest",
            "T. &lt;Example&gt;",
            "<svg",
            "0110",
            "g/s",
            "3 samples",
            "Print / Save as PDF",
        ] {
            assert!(doc.contains(yes), "missing {yes}");
        }
        for no in [
            "private job notes",
            "SECOND-CAR",
            "<intake>",
            "<Example>",
            "No issues reported in the completed checks",
        ] {
            assert!(!doc.contains(no));
        }
        let plain = app.export_report().unwrap();
        let normal = std::fs::read_to_string(plain).unwrap();
        for no in [
            "Technician signature",
            "Recommended next steps",
            "Recorded sensor readings",
        ] {
            assert!(!normal.contains(no));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), doc);
        app.reset_studio();
        assert!(app.studio.branding.draft.is_none());
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn saved_scan_copy_keeps_date_and_never_includes_current_traces() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _) = offline(tmp.path());
        app.vehicle.registration = "SAVED".into();
        let mut snapshot = app.snapshot();
        snapshot.at_ms = 1_700_000_000_000;
        let path = tmp.path().join("saved.json");
        save_json(&path, &snapshot).unwrap();
        let original = std::fs::read(&path).unwrap();
        app.scan_history.selected = Some((path.clone(), Arc::new(snapshot.clone())));
        app.live = true;
        app.vehicle.registration = "ACTIVE".into();
        for i in 1..=3 {
            app.apply_sample(base(i, i * 250));
        }
        assert!(!app.studio.feed.series(app.unit_preferences()).is_empty());
        let draft = app.prepare_customer(true).unwrap();
        assert!(draft.traces.is_empty());
        assert!(
            draft
                .source
                .contains(&recordings::recording_date(snapshot.at_ms))
        );
        let doc = draft.document().unwrap();
        assert!(doc.contains("SAVED") && !doc.contains("ACTIVE"));
        app.studio.branding.draft = Some(draft);
        app.live = false;
        let drawn = render(&mut app, Page::Branding);
        assert!(drawn.iter().any(|l| l.contains("Save customer copy")));
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
    #[test]
    fn graph_separates_missing_samples_and_escapes_all_dynamic_text() {
        let mut s = Series {
            label: "<signal>".into(),
            unit: "A&B".into(),
            ..Default::default()
        };
        for (ms, value) in [
            (1, Some(0.)),
            (3, None),
            (4, Some(5.)),
            (5, Some(1.)),
            (3005, Some(2.)),
        ] {
            s.points.push(GraphPoint { at_ms: ms, value });
        }
        let html = chart(&s).unwrap();
        assert!(html.contains("&lt;signal&gt;") && html.contains("A&amp;B"));
        assert_eq!(html.matches("<circle").count(), 4);
        assert_eq!(html.matches("<path d=").count(), 2); // one guide and one contiguous line
    }
}
