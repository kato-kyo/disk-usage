#![windows_subsystem = "windows"]
use disk_usage::cache;
use disk_usage::cleanup::{self, Candidate, Kind};
use disk_usage::model::*;
use disk_usage::scan::{self, Mode, Options, Progress};
use disk_usage::win;
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, Ui, vec2};
use std::collections::HashSet;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, mpsc};
use std::time::Duration;

fn main() -> eframe::Result {
    // 管理者での再起動時に「--scan D: [--skip-small] [--full-speed] [--exclude=名前]」を受け取る
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1320.0, 800.0])
            .with_min_inner_size([800.0, 500.0]),
        ..Default::default()
    };
    eframe::run_native(
        concat!("Disk Usage ", env!("CARGO_PKG_VERSION")),
        opts,
        Box::new(move |cc| {
            let mut app = App::new(&cc.egui_ctx, args);
            if app.running.is_none()
                && let Some(s) = cache::dir().and_then(|d| cache::latest(&d))
            {
                app.set_scan(s);
            }
            Ok(Box::new(app))
        }),
    )
}

struct Running {
    prog: Arc<Progress>,
    rx: mpsc::Receiver<Result<Scan, String>>,
    start: std::time::Instant,
    current: String,
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Map,
    Files,
    Cleanup,
    Exts,
    Issues,
}

struct App {
    drives: Vec<win::Drive>,
    drives_rx: mpsc::Receiver<Option<win::Drive>>,
    admin: bool,
    path: String,
    skip_small: bool,
    store: bool,
    full_speed: bool,
    exclude: String,
    running: Option<Running>,
    message: String,
    scan: Option<Scan>,
    top_files: Vec<u32>,
    cleanup: Vec<Candidate>,
    /// 整理候補の絞り込み。None はすべて
    kind: Option<Kind>,
    expanded: HashSet<u32>,
    selected: u32,
    rows: Vec<Row>,
    scroll_to: Option<usize>,
    tab: Tab,
}

#[derive(Clone, Copy)]
struct Row {
    /// 小さいファイルの合計行では、親フォルダの番号
    id: u32,
    depth: u16,
    small: bool,
}

fn load_drives(ctx: &egui::Context) -> mpsc::Receiver<Option<win::Drive>> {
    let (tx, rx) = mpsc::channel();
    for l in win::drive_letters() {
        let (tx, ctx) = (tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(win::drive(l));
            ctx.request_repaint();
        });
    }
    rx
}

impl App {
    fn new(ctx: &egui::Context, args: Vec<String>) -> Self {
        let dir = std::env::var("SystemRoot").unwrap_or("C:\\Windows".into());
        for f in ["YuGothM.ttc", "meiryo.ttc", "msgothic.ttc"] {
            if let Ok(b) = std::fs::read(format!("{dir}\\Fonts\\{f}")) {
                let mut fonts = egui::FontDefinitions::default();
                // 游ゴシックは字面が上に寄るため、少し下げて中央に合わせる
                let tweak = egui::FontTweak {
                    y_offset_factor: if f == "YuGothM.ttc" { 0.17 } else { 0.0 },
                    ..Default::default()
                };
                fonts.font_data.insert(
                    "jp".into(),
                    Arc::new(egui::FontData::from_owned(b).tweak(tweak)),
                );
                for fam in fonts.families.values_mut() {
                    fam.insert(0, "jp".into());
                }
                ctx.set_fonts(fonts);
                break;
            }
        }
        let mut app = App {
            drives: vec![],
            drives_rx: load_drives(ctx),
            admin: win::is_admin(),
            path: String::new(),
            store: cache::dir().is_some_and(|d| cache::enabled(&d)),
            skip_small: args.iter().any(|a| a == "--skip-small"),
            full_speed: args.iter().any(|a| a == "--full-speed"),
            exclude: args
                .iter()
                .find_map(|a| a.strip_prefix("--exclude="))
                .unwrap_or("")
                .into(),
            running: None,
            message: String::new(),
            scan: None,
            top_files: vec![],
            cleanup: vec![],
            kind: None,
            expanded: HashSet::new(),
            selected: 0,
            rows: vec![],
            scroll_to: None,
            tab: Tab::Map,
        };
        if let Some(i) = args.iter().position(|a| a == "--scan")
            && let Some(p) = args.get(i + 1)
        {
            app.path = p.clone();
            app.start(ctx, false);
        }
        app
    }

    fn start(&mut self, ctx: &egui::Context, shallow: bool) {
        let opt = Options {
            mode: Mode::Auto,
            shallow,
            skip_small: self.skip_small,
            exclude: self.exclude.split(',').map(str::to_string).collect(),
            full_speed: self.full_speed,
            ..Default::default()
        };
        let prog = Arc::new(Progress::default());
        let (tx, rx) = mpsc::channel();
        let (p, path, ctx) = (prog.clone(), self.path.clone(), ctx.clone());
        std::thread::spawn(move || {
            let mut r = scan::run(&path, &opt, &p);
            if let Ok(s) = &mut r
                && !s.shallow
                && let Some(Err(e)) = cache::dir().map(|d| cache::store(&d, s))
            {
                s.note = Some(format!("次回表示用の結果を保存できません: {e}"));
            }
            let _ = tx.send(r);
            ctx.request_repaint();
        });
        self.running = Some(Running {
            prog,
            rx,
            start: std::time::Instant::now(),
            current: String::new(),
        });
        self.message.clear();
    }

    fn restart_as_admin(&mut self, ctx: &egui::Context) {
        let Some(root) = win::normalize(&self.path)
            .ok()
            .and_then(|p| win::drive_root(&p))
        else {
            return;
        };
        let mut args = format!("--scan {root}:");
        if self.skip_small {
            args += " --skip-small";
        }
        if self.full_speed {
            args += " --full-speed";
        }
        let ex = self.exclude.replace('"', "");
        if !ex.is_empty() {
            args += &format!(" \"--exclude={}\"", ex.trim_end_matches('\\'));
        }
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        if win::run_as_admin(&exe, &args) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else {
            self.message = "管理者としての起動が取り消されました".into();
        }
    }

    /// ドライブを選ぶ。前回の結果があれば表示する
    fn select_drive(&mut self, path: String) {
        let root = win::normalize(&path).ok();
        self.path = path;
        self.message.clear();
        if self
            .scan
            .as_ref()
            .is_some_and(|s| Some(&s.root) == root.as_ref() && !s.shallow)
        {
            return;
        }
        match cache::dir().and_then(|d| cache::load(&d, &self.path)) {
            Some(s) => self.set_scan(s),
            None => self.scan = None,
        }
    }

    fn set_scan(&mut self, s: Scan) {
        self.top_files = s.top_files(500);
        self.cleanup = cleanup::find(&s);
        self.kind = None;
        self.path = s.root.clone();
        self.expanded = HashSet::from([0]);
        self.selected = 0;
        self.scan = Some(s);
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.rows.clear();
        let Some(s) = &self.scan else { return };
        // 深さ優先で並べる。小さいファイルの合計は子の最後に置く
        let mut stack = vec![Row {
            id: 0,
            depth: 0,
            small: false,
        }];
        while let Some(r) = stack.pop() {
            self.rows.push(r);
            if r.small || !self.expanded.contains(&r.id) {
                continue;
            }
            let n = &s.nodes[r.id as usize];
            if n.small.files > 0 {
                stack.push(Row {
                    id: r.id,
                    depth: r.depth + 1,
                    small: true,
                });
            }
            stack.extend(n.children().rev().map(|id| Row {
                id,
                depth: r.depth + 1,
                small: false,
            }));
        }
    }

    /// 選んだフォルダを、次に調べる場所にする
    fn retarget(&mut self) {
        if let Some(s) = &self.scan
            && self.running.is_none()
            && s.nodes[self.selected as usize].is_dir()
        {
            self.path = s.path(self.selected);
        }
    }

    /// 選択し、ツリーで見えるように親を開く
    fn reveal(&mut self, id: u32) {
        let Some(s) = &self.scan else { return };
        let mut i = id;
        while i != 0 {
            i = s.nodes[i as usize].parent;
            self.expanded.insert(i);
        }
        self.selected = id;
        self.retarget();
        self.rebuild();
        self.scroll_to = self.rows.iter().position(|r| r.id == id && !r.small);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(d) = self.drives_rx.try_recv() {
            self.drives.extend(d);
            self.drives.sort_by_key(|d| d.letter);
        }
        let Some(r) = &self.running else { return };
        match r.rx.try_recv() {
            Ok(res) => {
                self.running = None;
                match res {
                    Ok(s) => {
                        self.message = s.note.clone().unwrap_or_default();
                        self.set_scan(s);
                    }
                    Err(e) => self.message = e,
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.running = None;
                self.message = "スキャンが異常終了しました".into();
            }
            Err(_) => ctx.request_repaint_after(Duration::from_millis(150)),
        }
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let idle = self.running.is_none();
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("ドライブ").strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(idle, egui::Button::new("更新").small())
                    .clicked()
                {
                    self.drives.clear();
                    self.drives_rx = load_drives(&ctx);
                }
            });
        });
        ui.add_space(4.0);
        // 下の設定欄の分を残し、ドライブが多いときは一覧だけをスクロールさせる
        let room = (ui.available_height() - 250.0).max(80.0);
        let current = win::normalize(&self.path)
            .ok()
            .and_then(|p| p.chars().next());
        let mut go = None;
        egui::ScrollArea::vertical()
            .id_salt("drives")
            .max_height(room)
            .show(ui, |ui| {
                for d in &self.drives {
                    if drive_card(ui, d, idle, current == Some(d.letter)) {
                        go = Some(format!("{}:", d.letter));
                    }
                }
            });
        if let Some(p) = go {
            self.select_drive(p);
        }

        ui.add_space(8.0);
        ui.separator();
        ui.label(RichText::new("設定").strong());
        ui.add_enabled_ui(idle, |ui| {
            ui.checkbox(&mut self.skip_small, "細かいファイルをスキップ").on_hover_text(
                "node_modules や .git などを開かず、小さいファイルばかり続く場所は途中で打ち切ります。\n管理者での高速スキャンは全体を一度に読むため、対象外です",
            );
            ui.checkbox(&mut self.full_speed, "優先度を下げない")
                .on_hover_text("通常は、ほかの作業を妨げないよう低優先度で読みます");
            ui.label("除外フォルダ名");
            ui.add(
                egui::TextEdit::singleline(&mut self.exclude)
                    .hint_text("カンマ区切り")
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(4.0);
            if ui
                .checkbox(&mut self.store, "結果を保存する")
                .on_hover_text(
                    "次からスキャンせずに表示できます。\n暗号化するので、この PC の自分のアカウントでしか開けません",
                )
                .changed()
                && let Some(Err(e)) = cache::dir().map(|d| cache::set_enabled(&d, self.store))
            {
                self.store = !self.store;
                self.message = format!("設定を変更できません: {e}");
            }
            if ui.button("保存データを消す…").clicked() {
                self.forget();
            }
        });
    }

    fn forget(&mut self) {
        let yes = rfd::MessageDialog::new()
            .set_title("Disk Usage")
            .set_description("保存した前回の結果をすべて消します。調べたファイル自体は消えません。")
            .set_buttons(rfd::MessageButtons::OkCancel)
            .show();
        if yes == rfd::MessageDialogResult::Ok
            && let Some(d) = cache::dir()
        {
            self.message = match cache::clear(&d) {
                Ok(n) => format!("{n} 件の保存データを消しました"),
                Err(e) => format!("消せませんでした: {e}"),
            };
        }
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let idle = self.running.is_none();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 580.0).clamp(140.0, 420.0);
            ui.add_enabled(
                idle,
                egui::TextEdit::singleline(&mut self.path)
                    .hint_text("調べるフォルダ")
                    .desired_width(width),
            );
            if ui.add_enabled(idle, egui::Button::new("参照…")).clicked()
                && let Some(p) = rfd::FileDialog::new().pick_folder()
            {
                self.path = p.to_string_lossy().into_owned();
            }
            if idle {
                let ready = !self.path.trim().is_empty();
                if ui
                    .add_enabled(ready, egui::Button::new("スキャン"))
                    .on_hover_text("サブフォルダの中まで、すべて調べます")
                    .clicked()
                {
                    self.start(&ctx, false);
                }
                if ui
                    .add_enabled(ready, egui::Button::new("直下のみ"))
                    .on_hover_text("サブフォルダを開かず、直下のファイルとフォルダだけを調べます")
                    .clicked()
                {
                    self.start(&ctx, true);
                }
            } else if ui.button("中止").clicked()
                && let Some(r) = &self.running
            {
                r.prog.cancel.store(true, Relaxed);
            }
            if !self.admin {
                let root = win::normalize(&self.path)
                    .ok()
                    .and_then(|p| win::drive_root(&p));
                let ntfs = root
                    .is_some_and(|r| self.drives.iter().any(|d| d.letter == r && d.fs == "NTFS"));
                if ui
                    .add_enabled(idle && ntfs, egui::Button::new("管理者で高速スキャン"))
                    .on_hover_text("NTFS の管理表を直接読みます。管理者として起動し直します")
                    .on_disabled_hover_text("NTFS ドライブ全体（例: D:）を指定すると使えます")
                    .clicked()
                {
                    self.restart_as_admin(&ctx);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(idle && self.scan.is_some(), egui::Button::new("保存…"))
                    .on_hover_text("スキャン結果をファイルに保存する")
                    .clicked()
                    && let Some(s) = &self.scan
                    && let Some(p) = rfd::FileDialog::new()
                        .add_filter("スキャン結果", &["json"])
                        .set_file_name("disk-usage.json")
                        .save_file()
                {
                    self.message = s
                        .save(&p)
                        .map_or_else(|e| e, |_| format!("保存しました: {}", p.display()));
                }
                if ui
                    .add_enabled(idle, egui::Button::new("開く…"))
                    .on_hover_text("保存したスキャン結果を開く")
                    .clicked()
                    && let Some(p) = rfd::FileDialog::new()
                        .add_filter("スキャン結果", &["json"])
                        .pick_file()
                {
                    match Scan::load(&p) {
                        Ok(s) => {
                            self.set_scan(s);
                            self.message = format!("保存結果を表示中: {}", p.display());
                        }
                        Err(e) => self.message = e,
                    }
                }
            });
        });
        ui.add_space(6.0);
    }

    /// 結果がまだないときの案内
    fn welcome(&self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.38);
            if self.running.is_some() {
                ui.add(egui::Spinner::new().size(28.0));
                ui.add_space(10.0);
                ui.label(RichText::new(format!("{} を調べています", self.path)).size(18.0));
            } else {
                let text = if self.path.is_empty() {
                    "調べる場所を選んで、「スキャン」を押してください".to_string()
                } else {
                    format!(
                        "{} の前回の結果はありません。「スキャン」を押してください",
                        self.path
                    )
                };
                ui.label(RichText::new(text).size(18.0));
                ui.add_space(6.0);
                ui.label(
                    RichText::new("「直下のみ」は、サブフォルダを開かずに一覧だけを調べます")
                        .weak(),
                );
            }
        });
    }

    fn status(&mut self, ui: &mut Ui) {
        if let Some(r) = &mut self.running {
            r.prog.read_current(&mut r.current);
            ui.horizontal(|ui| {
                ui.spinner();
                let pm = r.prog.permille.load(Relaxed);
                let head = if pm > 0 {
                    format!("{}%  ", pm / 10)
                } else {
                    String::new()
                };
                ui.label(format!(
                    "{head}{} 件  {}  {:.0} 秒",
                    commas(r.prog.files.load(Relaxed)),
                    human(r.prog.bytes.load(Relaxed)),
                    r.start.elapsed().as_secs_f32()
                ));
                ui.add(egui::Label::new(RichText::new(&r.current).weak()).truncate());
            });
            return;
        }
        ui.horizontal_wrapped(|ui| {
            if let Some(s) = &self.scan {
                let r = &s.nodes[0];
                ui.label(format!("占有量 {}", human(r.alloc)));
                ui.label(format!("見かけ {}", human(r.size)));
                ui.label(format!("{} ファイル", commas(r.files)));
                ui.label(format!(
                    "{} 方式 {:.1} 秒",
                    s.method,
                    s.elapsed_ms as f64 / 1000.0
                ));
                if let Some(u) = s.volume_used {
                    ui.label(format!(
                        "ドライブ使用量との差 {}",
                        human(u.abs_diff(r.alloc))
                    ))
                    .on_hover_text(
                        "権限がなく読めない場所、復元ポイント、ファイルシステムの管理領域などです",
                    );
                }
                if s.shallow {
                    ui.label(RichText::new("直下のみ（サブフォルダの中は未調査）").strong());
                }
                if s.is_partial() {
                    ui.label(RichText::new("⚠ スキップあり（合計は実際より少ない）").strong());
                }
            }
            if !self.message.is_empty() {
                ui.label(&self.message);
            }
        });
    }

    fn tree(&mut self, ui: &mut Ui) {
        let Some(s) = &self.scan else { return };
        let (h, pad) = (22.0, 6.0);
        let total = s.nodes[0].alloc.max(1);
        let mut toggle = None;
        let mut select = None;
        let font = FontId::proportional(13.0);
        let (ink, weak, bar) = (
            ui.visuals().text_color(),
            ui.visuals().weak_text_color(),
            folder_color(ui),
        );

        ui.label(cache::taken_at(s));
        ui.horizontal(|ui| {
            ui.label(RichText::new("名前").weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new("占有量 ／ 全体比").weak());
            });
        });
        ui.spacing_mut().item_spacing.y = 0.0;
        let mut area = egui::ScrollArea::vertical().auto_shrink(false);
        if let Some(i) = self.scroll_to.take() {
            area = area.vertical_scroll_offset((i as f32 * h - 150.0).max(0.0));
        }
        area.show_rows(ui, h, self.rows.len(), |ui, range| {
            for row in &self.rows[range] {
                let n = &s.nodes[row.id as usize];
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
                let resp = ui.interact(
                    rect,
                    ui.scope_id().with((row.id, row.small)),
                    Sense::click(),
                );
                let p = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
                if !row.small && row.id == self.selected {
                    p.rect_filled(
                        rect,
                        3.0,
                        ui.visuals().selection.bg_fill.gamma_multiply(0.45),
                    );
                } else if resp.hovered() {
                    p.rect_filled(
                        rect,
                        3.0,
                        ui.visuals().widgets.hovered.bg_fill.gamma_multiply(0.5),
                    );
                }
                let alloc = if row.small { n.small.alloc } else { n.alloc };
                let frac = alloc as f32 / total as f32;
                let unknown = !row.small && n.flags & UNSCANNED != 0;
                let y = rect.center().y;
                let right = rect.right() - pad;
                p.text(
                    Pos2::new(right, y),
                    Align2::RIGHT_CENTER,
                    if unknown {
                        String::new()
                    } else {
                        format!("{:.1}%", frac * 100.0)
                    },
                    font.clone(),
                    weak,
                );
                p.text(
                    Pos2::new(right - 52.0, y),
                    Align2::RIGHT_CENTER,
                    if unknown { "—".into() } else { human(alloc) },
                    font.clone(),
                    ink,
                );
                let track = Rect::from_min_max(
                    Pos2::new(right - 190.0, y - 4.0),
                    Pos2::new(right - 130.0, y + 4.0),
                );
                p.rect_filled(track, 2.0, weak.gamma_multiply(0.2));
                p.rect_filled(
                    Rect::from_min_size(track.min, vec2(track.width() * frac.min(1.0), 8.0)),
                    2.0,
                    bar,
                );

                let x = rect.left() + pad + row.depth as f32 * 14.0;
                let can_open = !row.small && (n.count > 0 || n.small.files > 0);
                if can_open {
                    let open = self.expanded.contains(&row.id);
                    let c = Pos2::new(x + 5.0, y);
                    let pts = if open {
                        vec![
                            c + vec2(-4.0, -2.5),
                            c + vec2(4.0, -2.5),
                            c + vec2(0.0, 3.5),
                        ]
                    } else {
                        vec![
                            c + vec2(-2.5, -4.0),
                            c + vec2(3.5, 0.0),
                            c + vec2(-2.5, 4.0),
                        ]
                    };
                    p.add(egui::Shape::convex_polygon(pts, weak, Stroke::NONE));
                }
                let (name, color) = if row.small {
                    (
                        format!(
                            "（{} 未満のファイル {} 件）",
                            human(s.keep_min),
                            commas(n.small.files)
                        ),
                        weak,
                    )
                } else {
                    let mark = if n.flags & LINK != 0 {
                        "  [リンク]"
                    } else if n.flags & UNSCANNED != 0 {
                        "  [未調査]"
                    } else if n.flags & SKIPPED != 0 {
                        "  [スキップ]"
                    } else if n.flags & ERROR != 0 {
                        "  [読み取り不可]"
                    } else {
                        ""
                    };
                    let slash = if n.is_dir() && row.id != 0 { "\\" } else { "" };
                    (
                        format!("{}{slash}{mark}", n.name),
                        if n.is_dir() { ink } else { weak },
                    )
                };
                let clip =
                    Rect::from_min_max(rect.min, Pos2::new(track.left() - 8.0, rect.bottom()));
                p.with_clip_rect(clip.intersect(ui.clip_rect())).text(
                    Pos2::new(x + 14.0, y),
                    Align2::LEFT_CENTER,
                    name,
                    font.clone(),
                    color,
                );

                if !row.small {
                    if resp.clicked() {
                        select = Some(row.id);
                        let on_arrow = resp.interact_pointer_pos().is_some_and(|q| q.x < x + 14.0);
                        if can_open && on_arrow {
                            toggle = Some(row.id);
                        }
                    }
                    if resp.double_clicked() && can_open {
                        toggle = Some(row.id);
                    }
                    item_menu(&resp, s, row.id);
                    resp.on_hover_ui(|ui| details(ui, s, row.id));
                }
            }
        });
        if let Some(id) = select {
            self.selected = id;
            self.retarget();
        }
        if let Some(id) = toggle {
            if !self.expanded.remove(&id) {
                self.expanded.insert(id);
            }
            self.rebuild();
        }
    }

    fn map(&mut self, ui: &mut Ui) {
        let Some(s) = &self.scan else { return };
        // ファイルを選んだときは、その親フォルダを描く
        let mut root = self.selected;
        if !s.nodes[root as usize].is_dir() {
            root = s.nodes[root as usize].parent;
        }
        let mut go = None;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(root != 0, egui::Button::new("上へ"))
                .clicked()
            {
                go = Some(s.nodes[root as usize].parent);
            }
            let mut chain = vec![root];
            while let Some(&i) = chain.last().filter(|i| **i != 0) {
                chain.push(s.nodes[i as usize].parent);
            }
            for (k, &i) in chain.iter().rev().enumerate() {
                if k > 0 {
                    ui.label(RichText::new("›").weak());
                }
                let name = &*s.nodes[i as usize].name;
                if i == root {
                    ui.label(RichText::new(name).strong());
                } else if ui.link(name).clicked() {
                    go = Some(i);
                }
            }
            ui.label(human(s.nodes[root as usize].alloc));
        });
        ui.horizontal(|ui| {
            for (c, t) in [
                (folder_color(ui), "フォルダ"),
                (file_color(ui), "ファイル"),
                (small_color(ui), "小さいファイルの合計"),
            ] {
                let (r, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                ui.painter().rect_filled(r, 2.0, c);
                ui.label(RichText::new(t).weak());
            }
        });
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click());
        let hover = resp.hover_pos();
        let mut hit = None;
        draw_map(ui, s, root, rect, 0, self.selected, hover, &mut hit);
        if let Some((id, small, r)) = hit {
            ui.painter().rect_stroke(
                r,
                2.0,
                Stroke::new(2.0, ui.visuals().strong_text_color()),
                egui::StrokeKind::Inside,
            );
            if !small && resp.clicked() {
                go = Some(id);
            }
            // 右クリックした時点の項目を、メニューが開いている間も保つ
            let key = resp.id.with("menu");
            if resp.secondary_clicked() {
                ui.data_mut(|d| d.insert_temp(key, id));
            }
            resp.clone().on_hover_ui_at_pointer(|ui| {
                if small {
                    let n = &s.nodes[id as usize];
                    ui.label(format!(
                        "{} 未満のファイル {} 件",
                        human(s.keep_min),
                        commas(n.small.files)
                    ));
                    ui.label(human(n.small.alloc));
                } else {
                    details(ui, s, id)
                }
            });
        }
        if let Some(id) = ui.data(|d| d.get_temp::<u32>(resp.id.with("menu")))
            && (id as usize) < s.nodes.len()
        {
            item_menu(&resp, s, id);
        }
        if let Some(id) = go {
            self.reveal(id);
        }
    }

    fn files(&mut self, ui: &mut Ui) {
        let Some(s) = &self.scan else { return };
        let mut go = None;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(
            ui,
            20.0,
            self.top_files.len(),
            |ui, range| {
                for &id in &self.top_files[range] {
                    let n = &s.nodes[id as usize];
                    ui.horizontal(|ui| {
                        ui.set_height(20.0);
                        ui.add_sized([80.0, 20.0], egui::Label::new(human(n.alloc)));
                        let r = ui.add(
                            egui::Button::selectable(id == self.selected, s.path(id)).truncate(),
                        );
                        if r.clicked() {
                            go = Some(id);
                        }
                        item_menu(&r, s, id);
                    });
                }
            },
        );
        if let Some(id) = go {
            self.reveal(id);
        }
    }

    fn cleanup(&mut self, ui: &mut Ui) {
        let Some(s) = &self.scan else { return };
        let size = |c: &Candidate| cleanup::gain(s, c.id);
        ui.horizontal_wrapped(|ui| {
            let sum = human(self.cleanup.iter().map(size).sum());
            ui.selectable_value(&mut self.kind, None, format!("すべて  {sum}"));
            for k in Kind::ALL {
                let sum: u64 = self.cleanup.iter().filter(|c| c.kind == k).map(size).sum();
                if sum > 0 {
                    ui.selectable_value(
                        &mut self.kind,
                        Some(k),
                        format!("{}  {}", k.label(), human(sum)),
                    )
                    .on_hover_text(k.advice());
                }
            }
        });
        let advice = self.kind.map_or(
            "名前からの推定です。消す前に、右クリックの「エクスプローラーで表示」で中身を確認してください",
            Kind::advice,
        );
        ui.label(RichText::new(advice).weak());
        ui.label(RichText::new(cleanup::caution(s)).weak());
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            for (w, t) in [(100.0, "空く見込み"), (80.0, "占有量"), (110.0, "種類")] {
                ui.add_sized([w, 18.0], egui::Label::new(RichText::new(t).weak()));
            }
            ui.label(RichText::new("場所").weak());
        });
        let rows: Vec<Candidate> = self
            .cleanup
            .iter()
            .copied()
            .filter(|c| self.kind.is_none_or(|k| c.kind == k))
            .collect();
        if rows.is_empty() {
            ui.label("見つかりませんでした");
        }
        let mut go = None;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(
            ui,
            20.0,
            rows.len(),
            |ui, range| {
                for c in &rows[range] {
                    ui.horizontal(|ui| {
                        ui.set_height(20.0);
                        ui.add_sized([100.0, 20.0], egui::Label::new(s.freeable_text(c.id)));
                        let alloc = human(s.nodes[c.id as usize].alloc);
                        ui.add_sized([80.0, 20.0], egui::Label::new(RichText::new(alloc).weak()));
                        ui.add_sized(
                            [110.0, 20.0],
                            egui::Label::new(RichText::new(c.kind.label()).weak()),
                        );
                        let r = ui.add(
                            egui::Button::selectable(c.id == self.selected, s.path(c.id))
                                .truncate(),
                        );
                        if r.clicked() {
                            go = Some(c.id);
                        }
                        item_menu(&r, s, c.id);
                        r.on_hover_ui(|ui| {
                            details(ui, s, c.id);
                            ui.label(c.kind.advice());
                        });
                    });
                }
            },
        );
        if let Some(id) = go {
            self.reveal(id);
        }
    }

    fn exts(&self, ui: &mut Ui) {
        let Some(s) = &self.scan else { return };
        let max = s.exts.first().map_or(1, |e| e.alloc.max(1));
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(
            ui,
            20.0,
            s.exts.len(),
            |ui, range| {
                for e in &s.exts[range] {
                    ui.horizontal(|ui| {
                        ui.set_height(20.0);
                        let name = if e.ext.is_empty() {
                            "(なし)".into()
                        } else {
                            format!(".{}", e.ext)
                        };
                        ui.add_sized([130.0, 20.0], egui::Label::new(name).truncate());
                        ui.add_sized([80.0, 20.0], egui::Label::new(human(e.alloc)));
                        ui.add_sized(
                            [110.0, 20.0],
                            egui::Label::new(format!("{} 件", commas(e.files))),
                        );
                        let w = (ui.available_width() - 10.0).max(0.0);
                        let (r, _) = ui.allocate_exact_size(vec2(w, 10.0), Sense::hover());
                        let r =
                            Rect::from_min_size(r.min, vec2(w * e.alloc as f32 / max as f32, 10.0));
                        ui.painter().rect_filled(r, 3.0, folder_color(ui));
                    });
                }
            },
        );
    }

    fn issues(&self, ui: &mut Ui) {
        let Some(s) = &self.scan else { return };
        if s.issues.is_empty() {
            ui.label("ありません");
        }
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(
            ui,
            20.0,
            s.issues.len(),
            |ui, range| {
                for i in &s.issues[range] {
                    let r = ui.add(
                        egui::Label::new(format!("[{}] {}", i.kind.label(), i.path))
                            .truncate()
                            .sense(Sense::click()),
                    );
                    r.context_menu(|ui| path_menu(ui, &i.path));
                    if !i.detail.is_empty() {
                        r.on_hover_text(&i.detail);
                    }
                }
            },
        );
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        self.draw(ui);
    }
}

impl App {
    fn draw(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        egui::Panel::left("drives_panel")
            .resizable(false)
            .exact_size(230.0)
            .show(ui, |ui| self.sidebar(ui));
        egui::Panel::top("bar").show(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("status").show(ui, |ui| self.status(ui));
        if self.scan.is_none() {
            egui::CentralPanel::default().show(ui, |ui| self.welcome(ui));
            return;
        }
        egui::Panel::left("tree")
            .resizable(true)
            .default_size(470.0)
            .min_size(320.0)
            .show(ui, |ui| self.tree(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            let n = self.scan.as_ref().map_or(0, |s| s.issues.len());
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Map, "マップ");
                ui.selectable_value(&mut self.tab, Tab::Files, "大きいファイル");
                ui.selectable_value(&mut self.tab, Tab::Cleanup, "整理候補");
                ui.selectable_value(&mut self.tab, Tab::Exts, "拡張子");
                ui.selectable_value(
                    &mut self.tab,
                    Tab::Issues,
                    format!("数えていない場所 ({n})"),
                );
            });
            ui.separator();
            match self.tab {
                Tab::Map => self.map(ui),
                Tab::Files => self.files(ui),
                Tab::Cleanup => self.cleanup(ui),
                Tab::Exts => self.exts(ui),
                Tab::Issues => self.issues(ui),
            }
        });
    }
}

/// ドライブ 1 台分の表示。クリックされたら true
fn drive_card(ui: &mut Ui, d: &win::Drive, enabled: bool, current: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 64.0), Sense::click());
    let resp = resp.on_hover_text(format!(
        "{} {} {}\n使用 {} / {}",
        d.label,
        d.fs,
        d.kind_long(),
        human(d.total - d.free),
        human(d.total)
    ));
    let v = ui.visuals();
    let dim = |c: Color32| {
        if enabled || current {
            c
        } else {
            c.gamma_multiply(0.5)
        }
    };
    let (ink, weak) = (dim(v.strong_text_color()), dim(v.weak_text_color()));
    let p = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    if current {
        p.rect_filled(rect, 6.0, v.selection.bg_fill.gamma_multiply(0.45));
    } else if enabled && resp.hovered() {
        p.rect_filled(rect, 6.0, v.widgets.hovered.bg_fill.gamma_multiply(0.6));
    }
    let r = rect.shrink2(vec2(10.0, 7.0));
    let (big, mid, small) = (
        FontId::proportional(15.0),
        FontId::proportional(13.0),
        FontId::proportional(11.0),
    );
    let name = p.text(
        r.left_top(),
        Align2::LEFT_TOP,
        format!("{}:", d.letter),
        big,
        ink,
    );
    let y = name.center().y;
    p.text(
        Pos2::new(name.right() + 8.0, y),
        Align2::LEFT_CENTER,
        d.kind(),
        small.clone(),
        weak,
    );
    p.text(
        Pos2::new(r.right(), y),
        Align2::RIGHT_CENTER,
        format!("空き {}", human(d.free)),
        mid,
        ink,
    );

    let free = d.free as f32 / d.total.max(1) as f32;
    let low = free < 0.05;
    let track = Rect::from_min_size(Pos2::new(r.left(), r.top() + 23.0), vec2(r.width(), 6.0));
    p.rect_filled(track, 3.0, v.weak_text_color().gamma_multiply(0.25));
    let fill = if low {
        Color32::from_rgb(0xdc, 0x3c, 0x3d)
    } else {
        folder_color(ui)
    };
    let used = vec2(track.width() * (1.0 - free), track.height());
    p.rect_filled(Rect::from_min_size(track.min, used), 3.0, dim(fill));

    let y = r.bottom() - 7.0;
    let rest = format!("残り {:.0}%", free * 100.0);
    let rest = p.text(
        Pos2::new(r.right(), y),
        Align2::RIGHT_CENTER,
        rest,
        small.clone(),
        if low { ink } else { weak },
    );
    let clip = Rect::from_min_max(rect.min, Pos2::new(rest.left() - 6.0, rect.bottom()));
    p.with_clip_rect(clip.intersect(ui.clip_rect())).text(
        Pos2::new(r.left(), y),
        Align2::LEFT_CENTER,
        &d.model,
        small,
        weak,
    );
    enabled && resp.clicked()
}

fn folder_color(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::from_rgb(0x33, 0x8c, 0xed)
    } else {
        Color32::from_rgb(0x25, 0x7d, 0xe0)
    }
}
fn file_color(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::from_rgb(0xe7, 0x66, 0x24)
    } else {
        Color32::from_rgb(0xf4, 0x72, 0x30)
    }
}
fn small_color(_: &Ui) -> Color32 {
    Color32::from_gray(0x80)
}

fn details(ui: &mut Ui, s: &Scan, id: u32) {
    let n = &s.nodes[id as usize];
    ui.label(s.path(id));
    ui.label(format!(
        "占有量 {}  見かけ {}",
        human(n.alloc),
        human(n.size)
    ));
    if n.is_dir() {
        ui.label(format!("{} ファイル", commas(n.files)));
    }
    if n.shared > 0 {
        ui.label(format!(
            "空く見込み {}（{} はほかと共有）",
            s.freeable_text(id),
            human(n.shared)
        ));
        for (to, n) in s.shared_with(id).into_iter().take(3) {
            ui.label(RichText::new(format!("共有先 {}  {}", human(n), s.path(to))).weak());
        }
    }
}

fn item_menu(r: &egui::Response, s: &Scan, id: u32) {
    r.context_menu(|ui| path_menu(ui, &s.path(id)));
}

fn path_menu(ui: &mut Ui, path: &str) {
    if ui.button("エクスプローラーで表示").clicked() {
        use std::os::windows::process::CommandExt;
        let arg = if win::drive_root(path).is_some() {
            path.to_string()
        } else {
            format!("/select,\"{path}\"")
        };
        let _ = std::process::Command::new("explorer.exe")
            .raw_arg(arg)
            .spawn();
        ui.close();
    }
    if ui.button("パスをコピー").clicked() {
        ui.ctx().copy_text(path.to_string());
        ui.close();
    }
}

/// 面積が値に比例し、なるべく正方形に近い長方形へ分割する。`v` は降順
fn squarify(v: &[f64], mut r: Rect) -> Vec<Rect> {
    let sum: f64 = v.iter().sum();
    let mut out = Vec::with_capacity(v.len());
    if sum <= 0.0 || r.width() <= 0.0 || r.height() <= 0.0 {
        return out;
    }
    let k = r.width() as f64 * r.height() as f64 / sum;
    let mut i = 0;
    while i < v.len() {
        let side = r.width().min(r.height()) as f64;
        if side < 1.0 {
            break;
        }
        let (mut j, mut row, mut best) = (i, 0.0, f64::INFINITY);
        while j < v.len() {
            let t = row + v[j] * k;
            let (hi, lo) = (v[i] * k, v[j] * k);
            if lo <= 0.0 {
                break;
            }
            let worst = (side * side * hi / (t * t)).max(t * t / (side * side * lo));
            if worst > best {
                break;
            }
            best = worst;
            row = t;
            j += 1;
        }
        if j == i {
            break;
        }
        let thick = (row / side) as f32;
        let wide = r.width() >= r.height();
        let mut at = if wide { r.top() } else { r.left() };
        for x in &v[i..j] {
            let len = (x * k / row * side) as f32;
            out.push(if wide {
                Rect::from_min_size(Pos2::new(r.left(), at), vec2(thick, len))
            } else {
                Rect::from_min_size(Pos2::new(at, r.top()), vec2(len, thick))
            });
            at += len;
        }
        if wide {
            r.min.x += thick
        } else {
            r.min.y += thick
        }
        i = j;
    }
    out
}

type Hit = Option<(u32, bool, Rect)>;

#[allow(clippy::too_many_arguments)]
fn draw_map(
    ui: &Ui,
    s: &Scan,
    id: u32,
    area: Rect,
    level: u32,
    sel: u32,
    hover: Option<Pos2>,
    hit: &mut Hit,
) {
    let n = &s.nodes[id as usize];
    // 見えない大きさの項目は省き、描画数を抑える
    let min = n.alloc as f64 * 12.0 / (area.width() as f64 * area.height() as f64).max(1.0);
    let mut items: Vec<(u32, bool, f64)> = n
        .children()
        .map(|c| (c, false, s.nodes[c as usize].alloc as f64))
        .take_while(|x| x.2 > min)
        .collect();
    if n.small.alloc as f64 > min {
        let at = items.partition_point(|x| x.2 >= n.small.alloc as f64);
        items.insert(at, (id, true, n.small.alloc as f64));
    }
    let values: Vec<f64> = items.iter().map(|x| x.2).collect();
    for ((cid, small, _), r) in items.iter().zip(squarify(&values, area)) {
        let r = r.shrink(1.0);
        if r.width() < 1.0 || r.height() < 1.0 {
            continue;
        }
        let c = &s.nodes[*cid as usize];
        let dir = !small && c.is_dir();
        let base = if *small {
            small_color(ui)
        } else if dir {
            folder_color(ui)
        } else {
            file_color(ui)
        };
        let nest = dir
            && level < 2
            && r.width() > 60.0
            && r.height() > 50.0
            && (c.count > 0 || c.small.files > 0);
        // 面積の大きい青が文字より目立たないよう、フォルダは抑えた色にする
        let fill = base.gamma_multiply(if nest {
            0.18
        } else if dir {
            0.6
        } else {
            0.85
        });
        ui.painter().rect_filled(r, 2.0, fill);
        if !small && *cid == sel {
            ui.painter().rect_stroke(
                r,
                2.0,
                Stroke::new(2.0, ui.visuals().strong_text_color()),
                egui::StrokeKind::Inside,
            );
        }
        if hover.is_some_and(|p| r.contains(p)) {
            *hit = Some((*cid, *small, r));
        }
        if r.width() > 40.0 && r.height() > 18.0 {
            let name = if *small {
                "小さいファイル"
            } else {
                &c.name
            };
            let size = human(if *small { c.small.alloc } else { c.alloc });
            let ink = if nest || dir {
                ui.visuals().strong_text_color()
            } else {
                Color32::WHITE
            };
            let p = ui
                .painter()
                .with_clip_rect(r.shrink(3.0).intersect(ui.clip_rect()));
            let at = r.min + vec2(5.0, 3.0);
            if nest || r.height() < 36.0 {
                p.text(
                    at,
                    Align2::LEFT_TOP,
                    format!("{name}  {size}"),
                    FontId::proportional(12.0),
                    ink,
                );
            } else {
                p.text(at, Align2::LEFT_TOP, name, FontId::proportional(12.0), ink);
                p.text(
                    at + vec2(0.0, 15.0),
                    Align2::LEFT_TOP,
                    size,
                    FontId::proportional(12.0),
                    ink,
                );
            }
        }
        if nest {
            let inner = Rect::from_min_max(r.min + vec2(3.0, 20.0), r.max - vec2(3.0, 3.0));
            draw_map(ui, s, *cid, inner, level + 1, sel, hover, hit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squarify_fills_area() {
        let v = [50.0, 30.0, 10.0, 6.0, 4.0];
        let area = Rect::from_min_size(Pos2::ZERO, vec2(300.0, 200.0));
        let r = squarify(&v, area);
        let by: Vec<f32> = r.iter().map(|r| r.area()).collect();
        assert_eq!(r.len(), 5);
        for (i, x) in v.iter().enumerate() {
            assert!((by[i] - *x as f32 * 600.0).abs() < 5.0);
            assert!(area.expand(0.1).contains_rect(r[i]));
        }
        assert!(squarify(&[], area).is_empty());
    }

    fn sample() -> Scan {
        let mut deep = Raw::dir("deep");
        deep.add_file("movie.mp4", 900 << 20, 900 << 20, 1000);
        deep.add_file("tiny.txt", 5, 4096, 5000);
        deep.add_file("old.log", 300 << 20, 300 << 20, 1000);
        deep.finish();
        let mut a = Raw::dir("alpha");
        a.children.push(deep);
        a.finish();
        let mut r = Raw::dir("Q:\\");
        r.children.push(a);
        r.add_file("other.iso", 500 << 20, 500 << 20, 1000);
        r.finish();
        Scan {
            root: "Q:\\".into(),
            method: "walk".into(),
            unix_time: 0,
            elapsed_ms: 1,
            keep_min: 1000,
            volume_used: Some(2 << 30),
            hardlink_dups: 0,
            links: None,
            shallow: false,
            note: None,
            exts: vec![ExtStat {
                ext: "mp4".into(),
                files: 1,
                size: 9,
                alloc: 9,
            }],
            issues: vec![Issue {
                path: "Q:\\x".into(),
                kind: IssueKind::SkippedName,
                detail: String::new(),
            }],
            nodes: flatten(r),
        }
    }

    struct Harness {
        ctx: egui::Context,
        app: App,
        time: f64,
    }

    impl Harness {
        /// 1 フレーム描画し、画面上の文字列と位置を返す
        fn frame(&mut self, events: Vec<egui::Event>) -> Vec<(String, Rect)> {
            self.time += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 780.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let app = &mut self.app;
            let out = self.ctx.run_ui(input, |ui| app.draw(ui));
            fn walk(s: &egui::Shape, v: &mut Vec<(String, Rect)>) {
                match s {
                    egui::Shape::Text(t) => v.push((
                        t.galley.text().to_string(),
                        Rect::from_min_size(t.pos, t.galley.size()),
                    )),
                    egui::Shape::Vec(x) => x.iter().for_each(|s| walk(s, v)),
                    _ => {}
                }
            }
            let mut v = vec![];
            out.shapes.iter().for_each(|s| walk(&s.shape, &mut v));
            v
        }

        fn find(&mut self, text: &str) -> Pos2 {
            self.find_rect(text).center()
        }

        fn find_rect(&mut self, text: &str) -> Rect {
            self.frame(vec![]);
            let all = self.frame(vec![]);
            all.iter()
                .find(|x| x.0 == text)
                .unwrap_or_else(|| panic!("{text} がない: {all:?}"))
                .1
        }

        fn click(&mut self, pos: Pos2) {
            // 直前の操作とダブルクリック扱いにならないよう間を空ける
            self.time += 1.0;
            let b = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            self.frame(vec![b(true)]);
            self.frame(vec![b(false)]);
        }
    }

    #[test]
    fn clicks_work() {
        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, vec![]);
        app.set_scan(sample());
        let id = |s: &App, n: &str| {
            s.scan
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .position(|x| &*x.name == n)
                .unwrap() as u32
        };
        let (alpha, deep, movie) = (id(&app, "alpha"), id(&app, "deep"), id(&app, "movie.mp4"));
        let mut u = Harness {
            ctx,
            app,
            time: 0.0,
        };

        // 三角印でフォルダが開き、もう一度で閉じる
        let row = u.find_rect("alpha\\");
        let arrow = Pos2::new(row.left() - 9.0, row.center().y);
        u.click(arrow);
        assert!(u.app.expanded.contains(&alpha));
        assert_eq!(u.app.selected, alpha);
        u.find("deep\\");
        u.click(arrow);
        assert!(!u.app.expanded.contains(&alpha));

        // ファイル一覧で選ぶと、ツリーの親が開く
        let p = u.find("大きいファイル");
        u.click(p);
        assert!(u.app.tab == Tab::Files);
        let p = u.find("Q:\\alpha\\deep\\movie.mp4");
        u.click(p);
        assert_eq!(u.app.selected, movie);
        assert!(u.app.expanded.contains(&alpha) && u.app.expanded.contains(&deep));

        // 整理候補から選ぶと、ツリーで表示される
        let p = u.find("整理候補");
        u.click(p);
        let p = u.find("ログ・ダンプ  300.0 MB");
        u.click(p);
        assert_eq!(u.app.kind, Some(Kind::Log));
        let p = u.find("Q:\\alpha\\deep\\old.log");
        u.click(p);
        assert_eq!(u.app.selected, id(&u.app, "old.log"));

        // マップの「上へ」で親フォルダに移る
        let p = u.find("マップ");
        u.click(p);
        let p = u.find("上へ");
        u.click(p);
        assert_eq!(u.app.selected, alpha);

        // パンくずでルートへ戻る（ツリーにも同じ文字列があるため、選択の変化で確かめる）
        let p = u.find("Q:\\");
        u.click(p);
        assert_eq!(u.app.selected, 0);

        for (label, tab) in [("拡張子", Tab::Exts), ("数えていない場所 (1)", Tab::Issues)]
        {
            let p = u.find(label);
            u.click(p);
            assert!(u.app.tab == tab);
            u.frame(vec![]);
        }
    }

    #[test]
    fn scans_only_on_button() {
        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, vec![]);
        app.drives = vec![win::Drive {
            letter: 'A',
            label: String::new(),
            fs: "NTFS".into(),
            media: win::Media::Ssd,
            bus: "SATA",
            model: "TEST".into(),
            total: 100,
            free: 50,
        }];
        let mut u = Harness {
            ctx,
            app,
            time: 0.0,
        };
        let p = u.find("A:");
        u.click(p);
        assert_eq!(u.app.path, "A:");
        assert!(u.app.running.is_none(), "ドライブを選んだだけでは始めない");

        u.app.path = env!("CARGO_MANIFEST_DIR").into();
        let p = u.find("直下のみ");
        u.click(p);
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while u.app.scan.is_none() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
            u.frame(vec![]);
        }
        let s = u.app.scan.as_ref().expect("終わらない");
        assert!(s.shallow);
        let src = s.nodes.iter().position(|n| &*n.name == "src").unwrap() as u32;
        assert!(s.nodes[src as usize].flags & UNSCANNED != 0);

        // フォルダを選ぶと次の対象になる
        let p = u.find("src\\  [未調査]");
        u.click(p);
        assert_eq!(u.app.selected, src);
        assert!(u.app.path.ends_with("disk-usage\\src"), "{}", u.app.path);
        assert!(u.app.running.is_none());
    }
}
