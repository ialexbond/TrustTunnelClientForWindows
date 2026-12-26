//! Decoy site for the server camouflage (phase 39, CAM-02 and CAM-03).
//!
//! Pure functions only, no SSH: `render_site` turns the sign-in template into one server's own
//! page (D-15), and the upload validator and preview builder (D-16) approve a user's own site.
//! The server pipeline moves only bytes that this module produced or approved.
#![cfg_attr(not(test), allow(dead_code))]

use regex::{Captures, Regex};
use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::sync::LazyLock;

/// The rendered files of one server's decoy site, plus what the install and the verification
/// steps need.
pub(crate) struct SiteFiles {
    /// `(path relative to the site root, bytes)`.
    pub files: Vec<(String, Vec<u8>)>,
    /// What the page server answers besides the files.
    pub answers: SiteAnswers,
    /// 12 hex characters present in `index.html`; the post-install check greps for it.
    pub marker: String,
}

/// What the page server of the decoy site answers besides the files. The script of the page asks
/// the same two addresses, so both always come from one seed. Everything but the version is fixed
/// text from the lists below, safe inside the settings of nginx.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SiteAnswers {
    /// Address of the status answer.
    pub health_path: &'static str,
    /// Its body, carrying this variant's version string.
    pub health_json: String,
    /// Address of the sign-in, which refuses every attempt.
    pub session_path: &'static str,
    /// Body of the refusal (401).
    pub refused_json: &'static str,
    /// Body of the answer to anything but a POST (405).
    pub method_json: &'static str,
    /// Folder of the style sheet and the script, without slashes.
    pub assets_dir: &'static str,
    /// How long a browser may keep them (`expires` of nginx).
    pub assets_age: &'static str,
}

const INDEX_TEMPLATE: &str = include_str!("../../assets/camouflage/index.html");
const CSS_TEMPLATE: &str = include_str!("../../assets/camouflage/app.css");
const JS_TEMPLATE: &str = include_str!("../../assets/camouflage/app.js");
const NOT_FOUND_TEMPLATE: &str = include_str!("../../assets/camouflage/404.html");

/// Invented cloud-themed names with a matching Russian tagline. None of them is a real brand.
const BRANDS: &[(&str, &str)] = &[
    ("Aelora", "Личное облако"),
    ("Brumeo", "Домашнее хранилище"),
    ("Cirrane", "Ваши файлы под рукой"),
    ("Cumulis", "Частное хранилище"),
    ("Dovrek", "Облако для семьи"),
    ("Eskarn", "Файлы и фотографии"),
    ("Fjellby", "Личный архив"),
    ("Galvane", "Хранилище документов"),
    ("Heliora", "Синхронизация файлов"),
    ("Ivenor", "Своё облако"),
    ("Jovara", "Надёжный архив"),
    ("Kestrin", "Личное облако"),
    ("Lumora", "Фото и документы"),
    ("Mirelle", "Семейный архив"),
    ("Nubira", "Облачное хранилище"),
    ("Orvane", "Файлы всегда рядом"),
    ("Pelagra", "Частное облако"),
    ("Quillon", "Рабочие документы"),
    ("Rivanto", "Доступ к вашим файлам"),
    ("Solvane", "Личное хранилище"),
    ("Tirnaval", "Облако для команды"),
    ("Umbrane", "Домашний архив"),
    ("Vesperin", "Файлы и резервные копии"),
    ("Wolkenhof", "Приватное облако"),
    ("Yardelo", "Облако для дома"),
    ("Zephira", "Общий доступ к файлам"),
];

const LOADER_TEXTS: &[&str] = &[
    "Загрузка…",
    "Проверяем сессию…",
    "Подключение…",
    "Один момент…",
];

/// Neutral answers to "forgot password": the page has no recovery, only an administrator.
const FORGOT_TEXTS: &[&str] = &[
    "Для восстановления доступа обратитесь к администратору.",
    "Восстановление доступа выполняет администратор.",
    "Если вы забыли пароль, напишите администратору.",
];

/// Every sentence and address below is drawn per server as well: a scanner that knows one decoy
/// page must not find the same words, names or answers on the next one. What stays the same is the
/// build of the page; a server that must not share even that gets a page of its own (D-16).
const USER_LABELS: &[&str] = &[
    "Логин",
    "Имя пользователя",
    "Логин или почта",
    "Пользователь",
    "Учётная запись",
];
const REMEMBER_TEXTS: &[&str] = &[
    "Запомнить меня",
    "Не выходить",
    "Оставаться в системе",
    "Запомнить этот компьютер",
];
const FORGOT_LINKS: &[&str] = &[
    "Забыли пароль?",
    "Не помню пароль",
    "Восстановить доступ",
    "Не получается войти?",
];
const ENTER_TEXTS: &[&str] = &["Войти", "Вход", "Продолжить", "Открыть"];
const EMPTY_TEXTS: &[&str] = &[
    "Введите логин и пароль.",
    "Укажите логин и пароль.",
    "Заполните оба поля.",
    "Нужны логин и пароль.",
];
const OFTEN_TEXTS: &[&str] = &[
    "Слишком много попыток. Подождите минуту.",
    "Попыток слишком много, попробуйте позже.",
    "Вход временно закрыт. Попробуйте через минуту.",
];
const WRONG_TEXTS: &[&str] = &[
    "Неверный логин или пароль.",
    "Логин или пароль не подходят.",
    "Неправильный логин или пароль.",
    "Войти не удалось: проверьте логин и пароль.",
];
const DOWN_TEXTS: &[&str] = &[
    "Нет связи с сервером. Попробуйте позже.",
    "Сервер не отвечает. Попробуйте позже.",
    "Сервис недоступен. Повторите попытку позже.",
];
/// `(title of the sign-in page, title of the 404 page)`; `@` is the product.
const TITLES: &[(&str, &str)] = &[
    ("@ — вход", "@ — страница не найдена"),
    ("Вход — @", "Страница не найдена — @"),
    ("@ | Вход", "@ | 404"),
    ("@: вход", "@: страница не найдена"),
    ("@", "404 — @"),
    ("Вход в @", "Нет такой страницы — @"),
];
const MISSING_TEXTS: &[&str] = &[
    "Такой страницы нет.",
    "Адрес не найден или страница удалена.",
    "По этому адресу ничего нет.",
    "Возможно, ссылка устарела.",
];
const BACK_LINKS: &[&str] = &[
    "На главную",
    "Вернуться на главную",
    "К странице входа",
    "Открыть главную страницу",
];

const ASSET_DIRS: &[&str] = &["assets", "static", "dist", "res", "public", "files"];
const ASSET_AGES: &[&str] = &["1d", "7d", "14d", "30d"];
const CSS_STEMS: &[&str] = &["app", "main", "style", "styles", "index", "theme"];
const JS_STEMS: &[&str] = &["app", "main", "index", "bundle", "login", "site"];
const HEALTH_PATHS: &[&str] = &[
    "/api/health",
    "/api/status",
    "/api/ping",
    "/api/version",
    "/api/info",
    "/api/v1/status",
    "/status",
    "/healthz",
];
const SESSION_PATHS: &[&str] = &[
    "/api/session",
    "/api/login",
    "/api/auth",
    "/api/auth/login",
    "/api/v1/auth",
    "/api/v1/session",
    "/api/sign-in",
    "/auth/login",
];
/// Bodies of the status answer; `@` is the version.
const HEALTH_BODIES: &[&str] = &[
    r#"{"status":"ok","version":"@"}"#,
    r#"{"ok":true,"version":"@"}"#,
    r#"{"status":"up","build":"@"}"#,
    r#"{"state":"ready","release":"@"}"#,
    r#"{"healthy":true,"version":"@"}"#,
    r#"{"version":"@","maintenance":false}"#,
];
/// `(answer to a sign-in, answer to anything but a POST)`.
const REFUSALS: &[(&str, &str)] = &[
    (
        r#"{"error":"invalid_credentials"}"#,
        r#"{"error":"method_not_allowed"}"#,
    ),
    (
        r#"{"message":"Invalid login or password"}"#,
        r#"{"message":"Method not allowed"}"#,
    ),
    (
        r#"{"code":401,"error":"unauthorized"}"#,
        r#"{"code":405,"error":"method not allowed"}"#,
    ),
    (
        r#"{"success":false,"error":"wrong_login"}"#,
        r#"{"success":false,"error":"bad_method"}"#,
    ),
    (
        r#"{"detail":"Incorrect username or password"}"#,
        r#"{"detail":"Method Not Allowed"}"#,
    ),
    (
        r#"{"ok":false,"reason":"auth_failed"}"#,
        r#"{"ok":false,"reason":"wrong_method"}"#,
    ),
];

/// Names the templates leave open: classes, ids (also the names of the form fields), variables and
/// animations of the style sheet.
const PAGE_NAMES: &[&str] = &[
    "c_sky",
    "c_boot",
    "c_spinner",
    "c_card",
    "c_brand",
    "c_logo",
    "c_sub",
    "c_row",
    "c_check",
    "c_msg",
    "c_info",
    "c_dot",
    "i_boot",
    "i_app",
    "i_form",
    "i_user",
    "i_pass",
    "i_remember",
    "i_forgot",
    "i_msg",
    "i_submit",
    "v_bg",
    "v_card",
    "v_line",
    "v_text",
    "v_muted",
    "v_accent",
    "v_accent_hi",
    "v_error",
    "k_spin",
    "k_rise",
];
/// Names of the script, each a letter of its own.
const SCRIPT_NAMES: &[&str] = &[
    "j_loader_ms",
    "j_answer_ms",
    "j_boot",
    "j_app",
    "j_form",
    "j_msg",
    "j_submit",
    "j_user",
    "j_pass",
    "j_pause",
    "j_range",
    "j_show",
    "j_text",
    "j_info",
    "j_event",
    "j_started",
    "j_answer",
    "j_wait",
];
const MARK_ATTRIBUTES: &[&str] = &["data-rev", "data-build", "data-release", "data-v"];
const MARK_METAS: &[&str] = &["build", "revision", "release", "app-build"];

const STAR_COLORS: &[&str] = &["#fff", "#cfe0ff", "#dfe8ff"];
const STAR_SIZES: &[&str] = &["1px", "1px", "1.5px"];

/// Small deterministic generator (SplitMix64). Written here instead of using the `rand` crate so
/// that a stored seed reproduces the same site on any build of the app.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// Uniform integer in `lo..=hi`.
    fn between(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.below(hi - lo + 1)
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }

    /// A name that is new on this page: a letter and four to six letters or digits.
    fn name(&mut self, used: &mut HashSet<String>) -> String {
        const FIRST: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
        const REST: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
        loop {
            let length = self.between(4, 6);
            let mut name = String::from(char::from(self.pick(FIRST)));
            name.extend((0..length).map(|_| char::from(self.pick(REST))));
            if used.insert(name.clone()) {
                return name;
            }
        }
    }
}

fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (u8, u8, u8) {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h.rem_euclid(360.0) / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let channel = |v: f64| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    (channel(r), channel(g), channel(b))
}

fn hex((r, g, b): (u8, u8, u8)) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn rgba((r, g, b): (u8, u8, u8), alpha: &str) -> String {
    format!("rgba({r}, {g}, {b}, {alpha})")
}

/// Colour set of one variant: the Luna palette rotated around the hue wheel.
struct Palette {
    bg: String,
    bg_hi: String,
    card: String,
    card_solid: String,
    line: String,
    text: String,
    muted: String,
    accent: String,
    accent_hi: String,
    input_bg: String,
    accent_glow: String,
}

impl Palette {
    fn new(hue: f64) -> Self {
        let bg = hsl_to_rgb(hue, 0.54, 0.10);
        let card = hsl_to_rgb(hue, 0.48, 0.13);
        let text = hsl_to_rgb(hue, 0.80, 0.96);
        let accent = hsl_to_rgb(hue, 1.0, 0.74);
        Palette {
            bg: hex(bg),
            bg_hi: hex(hsl_to_rgb(hue, 0.46, 0.26)),
            card: rgba(card, "0.86"),
            card_solid: hex(card),
            line: rgba(text, "0.14"),
            text: hex(text),
            muted: hex(hsl_to_rgb(hue, 0.31, 0.69)),
            accent: hex(accent),
            accent_hi: hex(hsl_to_rgb(hue, 1.0, 0.80)),
            input_bg: rgba(bg, "0.7"),
            accent_glow: rgba(accent, "0.2"),
        }
    }
}

/// Inner SVG of the 64x64 logo, in the variant's own colours.
fn logo_glyph(index: usize, fg: &str, bg: &str) -> String {
    match index {
        0 => format!(
            "<circle cx=\"32\" cy=\"32\" r=\"22\" fill=\"{fg}\"/><circle cx=\"42\" cy=\"26\" r=\"20\" fill=\"{bg}\"/>"
        ),
        1 => format!(
            "<circle cx=\"24\" cy=\"36\" r=\"9\" fill=\"{fg}\"/><circle cx=\"34\" cy=\"28\" r=\"12\" fill=\"{fg}\"/><circle cx=\"44\" cy=\"37\" r=\"8\" fill=\"{fg}\"/><rect x=\"24\" y=\"36\" width=\"20\" height=\"9\" fill=\"{fg}\"/>"
        ),
        2 => format!(
            "<circle cx=\"32\" cy=\"32\" r=\"20\" fill=\"none\" stroke=\"{fg}\" stroke-width=\"6\"/><circle cx=\"32\" cy=\"32\" r=\"7\" fill=\"{fg}\"/>"
        ),
        _ => format!(
            "<path d=\"M32 10 L51 21 V43 L32 54 L13 43 V21 Z\" fill=\"{fg}\"/><path d=\"M32 22 L42 28 V40 L32 46 L22 40 V28 Z\" fill=\"{bg}\"/>"
        ),
    }
}

/// Everything that differs between two servers, drawn from one seed.
struct Variant {
    product: &'static str,
    tagline: &'static str,
    version: String,
    years: String,
    /// Paths of the style sheet and the script, relative to the site root.
    css_path: String,
    js_path: String,
    glyph: usize,
    loader_text: &'static str,
    marker: String,
    palette: Palette,
    stars: String,
    radius: u64,
    card_width: u64,
    /// Loader pause range in ms, inside 450..=950.
    loader_ms: (u64, u64),
    /// Sign-in answer pause range in ms, inside 700..=1300.
    answer_ms: (u64, u64),
    forgot_text: &'static str,
    /// Names, sentences and the place of the marker: `{{key}}` values of the templates.
    drawn: Vec<(&'static str, String)>,
    answers: SiteAnswers,
    layout: Layout,
}

/// How the text of the page is laid out: no two builds of the same page need the same whitespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Layout {
    Indented,
    Flat,
    OneLine,
}

impl Layout {
    /// The templates end every statement and every declaration, so their lines may be joined.
    fn apply(self, text: &str) -> String {
        if self == Layout::Indented {
            return text.to_string();
        }
        let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let end = if self == Layout::Flat { "\n" } else { "" };
        lines.fold(String::with_capacity(text.len()), |mut out, line| {
            out.push_str(line);
            out.push_str(end);
            out
        })
    }
}

impl Variant {
    fn from_seed(seed: u64, year: i32) -> Self {
        let mut rng = Rng(seed);
        let (product, tagline) = rng.pick(BRANDS);
        let major = rng.between(3, 9);
        let mut minor = rng.between(0, 20);
        let patch = rng.between(0, 30);
        if major == 3 && minor == 8 {
            // Keeps the reference build's version string out of every rendered file.
            minor = 9;
        }
        let years = format!("20{}–{year}", rng.between(20, 24));
        let css_hash = rng.next() & 0xFF_FFFF;
        let js_hash = rng.next() & 0xFF_FFFF;
        let glyph = rng.below(4) as usize;
        let loader_text = rng.pick(LOADER_TEXTS);
        let marker = format!("{:012x}", rng.next() & 0xFFFF_FFFF_FFFF);
        let hue = 226.0 + 45.0 * rng.below(8) as f64 + rng.between(0, 14) as f64;
        let star_count = rng.between(6, 9);
        let stars = (0..star_count)
            .map(|_| {
                let size = rng.pick(STAR_SIZES);
                let x = rng.between(3, 97);
                let y = rng.between(3, 97);
                let color = rng.pick(STAR_COLORS);
                format!("radial-gradient({size} {size} at {x}% {y}%, {color} 50%, transparent 51%)")
            })
            .collect::<Vec<_>>()
            .join(",\n    ");
        let radius = rng.between(12, 20);
        let card_width = rng.between(360, 400);
        // Drawn last so that adding a variation point never moves the earlier ones.
        let loader_lo = rng.between(450, 650);
        let loader_ms = (loader_lo, loader_lo + rng.between(150, 300));
        let answer_lo = rng.between(700, 900);
        let answer_ms = (answer_lo, answer_lo + rng.between(250, 400));
        let forgot_text = rng.pick(FORGOT_TEXTS);
        let version = format!("{major}.{minor}.{patch}");
        let assets_dir = rng.pick(ASSET_DIRS);
        let (css_stem, js_stem) = (rng.pick(CSS_STEMS), rng.pick(JS_STEMS));
        let joint = rng.pick(&['.', '-']);
        let css_path = format!("{assets_dir}/{css_stem}{joint}{css_hash:06x}.css");
        let js_path = format!("{assets_dir}/{js_stem}{joint}{js_hash:06x}.js");
        let (refused_json, method_json) = rng.pick(REFUSALS);
        let answers = SiteAnswers {
            health_path: rng.pick(HEALTH_PATHS),
            health_json: rng.pick(HEALTH_BODIES).replace('@', &version),
            session_path: rng.pick(SESSION_PATHS),
            refused_json,
            method_json,
            assets_dir,
            assets_age: rng.pick(ASSET_AGES),
        };
        let drawn = drawn_values(&mut rng, product, &marker);
        let layout = rng.pick(&[Layout::Indented, Layout::Flat, Layout::OneLine]);
        Variant {
            product,
            tagline,
            version,
            years,
            css_path,
            js_path,
            glyph,
            loader_text,
            marker,
            palette: Palette::new(hue),
            stars,
            radius,
            card_width,
            loader_ms,
            answer_ms,
            forgot_text,
            drawn,
            answers,
            layout,
        }
    }

    /// Every `{{key}}` value that the templates use.
    fn pairs(&self) -> Vec<(&'static str, String)> {
        let p = &self.palette;
        let mut pairs = vec![
            ("product_name", self.product.to_string()),
            ("tagline", self.tagline.to_string()),
            ("version", self.version.clone()),
            ("years", self.years.clone()),
            ("css_path", self.css_path.clone()),
            ("js_path", self.js_path.clone()),
            ("health_path", self.answers.health_path.to_string()),
            ("session_path", self.answers.session_path.to_string()),
            ("logo_glyph", logo_glyph(self.glyph, &p.text, &p.card_solid)),
            ("loader_text", self.loader_text.to_string()),
            ("bg", p.bg.clone()),
            ("bg_hi", p.bg_hi.clone()),
            ("card", p.card.clone()),
            ("line", p.line.clone()),
            ("text", p.text.clone()),
            ("muted", p.muted.clone()),
            ("accent", p.accent.clone()),
            ("accent_hi", p.accent_hi.clone()),
            ("input_bg", p.input_bg.clone()),
            ("accent_glow", p.accent_glow.clone()),
            ("stars", self.stars.clone()),
            ("radius", self.radius.to_string()),
            ("card_width", self.card_width.to_string()),
            (
                "loader_ms",
                format!("{}, {}", self.loader_ms.0, self.loader_ms.1),
            ),
            (
                "answer_ms",
                format!("{}, {}", self.answer_ms.0, self.answer_ms.1),
            ),
            ("forgot_text", self.forgot_text.to_string()),
        ];
        pairs.extend(self.drawn.iter().cloned());
        pairs
    }

    /// One text file of the site: the template filled in and laid out.
    fn page(&self, raw: &str, pairs: &[(&str, String)]) -> Vec<u8> {
        self.layout.apply(&fill(&template(raw), pairs)).into_bytes()
    }

    fn favicon(&self) -> String {
        let p = &self.palette;
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 64 64\"><rect width=\"64\" height=\"64\" rx=\"14\" fill=\"{}\"/>{}</svg>\n",
            p.card_solid,
            logo_glyph(self.glyph, &p.text, &p.card_solid)
        )
    }
}

/// The names, the sentences and the place of the marker of one page.
fn drawn_values(rng: &mut Rng, product: &str, marker: &str) -> Vec<(&'static str, String)> {
    let mut used = HashSet::new();
    let mut values: Vec<(&'static str, String)> = PAGE_NAMES
        .iter()
        .map(|&key| (key, rng.name(&mut used)))
        .collect();

    // Each name of the script takes one of the letters that are left.
    let mut letters: Vec<char> = ('a'..='z').collect();
    for &key in SCRIPT_NAMES {
        let letter = letters.swap_remove(rng.below(letters.len() as u64) as usize);
        values.push((key, letter.to_string()));
    }

    let (title, title_404) = rng.pick(TITLES);
    values.push(("title", title.replace('@', product)));
    values.push(("title_404", title_404.replace('@', product)));
    for (key, texts) in [
        ("t_user", USER_LABELS),
        ("t_remember", REMEMBER_TEXTS),
        ("t_forgot", FORGOT_LINKS),
        ("t_enter", ENTER_TEXTS),
        ("t_empty", EMPTY_TEXTS),
        ("t_often", OFTEN_TEXTS),
        ("t_wrong", WRONG_TEXTS),
        ("t_down", DOWN_TEXTS),
        ("t_missing", MISSING_TEXTS),
        ("t_back", BACK_LINKS),
    ] {
        values.push((key, rng.pick(texts).to_string()));
    }

    // The check after the install looks for the marker only, wherever it stands.
    let attribute = format!(" {}=\"{marker}\"", rng.pick(MARK_ATTRIBUTES));
    let head = if rng.below(2) == 0 {
        format!(
            "<meta name=\"{}\" content=\"{marker}\">\n",
            rng.pick(MARK_METAS)
        )
    } else {
        format!("<!-- {marker} -->\n")
    };
    let (mut in_html, mut in_head, mut in_body) = (String::new(), String::new(), String::new());
    match rng.below(3) {
        0 => in_html = attribute,
        1 => in_head = head,
        _ => in_body = attribute,
    }
    values.push(("mark_html", in_html));
    values.push(("mark_head", in_head));
    values.push(("mark_body", in_body));
    values
}

/// Normalises line endings (a Windows checkout may hold CRLF) and drops the leading template note
/// (`/*@note ... @*/`), which is for maintainers and must never be served.
fn template(raw: &str) -> String {
    let text = raw.replace("\r\n", "\n");
    if text.starts_with("/*@note") {
        if let Some(end) = text.find("@*/\n") {
            return text[end + 4..].to_string();
        }
    }
    text
}

/// Replaces every `{{key}}` of `template`. A placeholder left over is a template bug and panics in
/// debug and test builds.
fn fill(template: &str, pairs: &[(&str, String)]) -> String {
    let mut out = template.to_string();
    for (key, value) in pairs {
        out = out.replace(&format!("{{{{{key}}}}}"), value);
    }
    debug_assert!(!out.contains("{{"), "unfilled placeholder in template");
    out
}

/// Renders the decoy site for `seed`. The same seed gives the same bytes within one version of the
/// app and one year: the footer names the current one.
pub(crate) fn render_site(seed: u64) -> SiteFiles {
    use chrono::Datelike as _;
    // A PC whose clock stands in the past must not date the page before the oldest build.
    render_site_in(seed, chrono::Local::now().year().max(2026))
}

fn render_site_in(seed: u64, year: i32) -> SiteFiles {
    let variant = Variant::from_seed(seed, year);
    let pairs = variant.pairs();
    let files = vec![
        (
            "index.html".to_string(),
            variant.page(INDEX_TEMPLATE, &pairs),
        ),
        (variant.css_path.clone(), variant.page(CSS_TEMPLATE, &pairs)),
        (variant.js_path.clone(), variant.page(JS_TEMPLATE, &pairs)),
        (
            "404.html".to_string(),
            variant.page(NOT_FOUND_TEMPLATE, &pairs),
        ),
        ("favicon.svg".to_string(), variant.favicon().into_bytes()),
        (
            "robots.txt".to_string(),
            b"User-agent: *\nDisallow: /\n".to_vec(),
        ),
    ];
    SiteFiles {
        files,
        answers: variant.answers,
        marker: variant.marker,
    }
}

/// Largest accepted upload (one file or one ZIP), in bytes.
pub(crate) const MAX_UPLOAD_BYTES: usize = 10_485_760;
/// Largest accepted single file after unpacking, in bytes.
pub(crate) const MAX_FILE_BYTES: u64 = 10_485_760;
/// Largest accepted size of all files together after unpacking, in bytes.
pub(crate) const MAX_TOTAL_BYTES: u64 = 31_457_280;
/// Most files in one site.
pub(crate) const MAX_FILES: usize = 300;
/// Deepest path, counted in segments (`a/b/c.html` is 3).
pub(crate) const MAX_DEPTH: usize = 6;
/// Extensions a site may contain; everything else is refused.
pub(crate) const ALLOWED_EXTENSIONS: &[&str] = &[
    "html",
    "htm",
    "css",
    "js",
    "mjs",
    "json",
    "txt",
    "xml",
    "svg",
    "png",
    "jpg",
    "jpeg",
    "gif",
    "webp",
    "avif",
    "ico",
    "woff",
    "woff2",
    "ttf",
    "otf",
    "webmanifest",
    "map",
];

/// A user's site that passed every check: static files only, safe relative names, `index.html`
/// at the root.
pub(crate) struct ValidatedSite {
    /// `(path relative to the site root, bytes)`, in archive order.
    pub files: Vec<(String, Vec<u8>)>,
    /// Sum of all file sizes in bytes.
    pub total_bytes: u64,
}

pub(crate) const SITE_TOO_BIG: &str = "SITE_TOO_BIG";
const SITE_NO_INDEX: &str = "SITE_NO_INDEX";
const SITE_FORBIDDEN_TYPE: &str = "SITE_FORBIDDEN_TYPE";
const SITE_UNSAFE_NAME: &str = "SITE_UNSAFE_NAME";
const SITE_TOO_MANY_FILES: &str = "SITE_TOO_MANY_FILES";
pub(crate) const SITE_UNREADABLE: &str = "SITE_UNREADABLE";

const ZIP_MAGIC: &[u8] = b"PK\x03\x04";
/// File-type bits of a Unix mode: only regular files and directories are allowed in an archive.
const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;
const S_IFDIR: u32 = 0o040_000;

/// One path segment: 1-64 characters of `A-Z a-z 0-9 . _ -`, not starting with a dot (SAFETY-01,
/// whitelist first). Everything else, including `..`, spaces, backslashes and non-ASCII, fails.
fn segment_is_safe(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 64
        && !segment.starts_with('.')
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn has_allowed_extension(name: &str) -> bool {
    let file = name.rsplit('/').next().unwrap_or(name);
    match file.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => {
            ALLOWED_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
        }
        _ => false,
    }
}

/// Approves a user's upload: one HTML file or a ZIP of static files. Errors are fixed codes
/// without file names (D-29), so the caller can show one plain reason.
pub(crate) fn validate_site_upload(bytes: &[u8]) -> Result<ValidatedSite, String> {
    if bytes.len() > MAX_UPLOAD_BYTES {
        return Err(SITE_TOO_BIG.to_string());
    }
    let site = if bytes.starts_with(ZIP_MAGIC) {
        validate_zip(bytes)?
    } else {
        validate_single_html(bytes)?
    };
    Ok(site)
}

/// A lone file is a page: it must be UTF-8 text with an `<html` or `<!doctype` marker.
fn validate_single_html(bytes: &[u8]) -> Result<ValidatedSite, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| SITE_FORBIDDEN_TYPE.to_string())?;
    let lower = text.to_ascii_lowercase();
    if !lower.contains("<html") && !lower.contains("<!doctype") {
        return Err(SITE_FORBIDDEN_TYPE.to_string());
    }
    Ok(ValidatedSite {
        files: vec![("index.html".to_string(), bytes.to_vec())],
        total_bytes: bytes.len() as u64,
    })
}

/// A file entry of the archive that passed the name checks, before its bytes are read.
struct PlannedFile {
    index: usize,
    name: String,
}

fn validate_zip(bytes: &[u8]) -> Result<ValidatedSite, String> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| SITE_UNREADABLE.to_string())?;
    // Directory entries are allowed but bounded, so the metadata pass below stays cheap.
    if archive.len() > MAX_FILES * 2 {
        return Err(SITE_TOO_MANY_FILES.to_string());
    }

    // Pass 1: names and entry kinds only, no bytes are unpacked.
    let mut planned: Vec<PlannedFile> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for index in 0..archive.len() {
        let entry = archive
            .by_index_data(index)
            .map_err(|_| SITE_UNREADABLE.to_string())?;
        let raw_name = entry
            .name()
            .map_err(|_| SITE_UNSAFE_NAME.to_string())?
            .into_owned();
        let special_mode = entry
            .unix_mode()
            .is_some_and(|mode| !matches!(mode & S_IFMT, 0 | S_IFREG | S_IFDIR));
        if entry.enclosed_name().is_none()
            || entry.is_symlink()
            || entry.encrypted()
            || special_mode
        {
            return Err(SITE_UNSAFE_NAME.to_string());
        }
        let is_dir = entry.is_dir();
        let path = raw_name.strip_suffix('/').unwrap_or(&raw_name);
        if !path.split('/').all(segment_is_safe) {
            return Err(SITE_UNSAFE_NAME.to_string());
        }
        if is_dir {
            continue;
        }
        if !has_allowed_extension(path) {
            return Err(SITE_FORBIDDEN_TYPE.to_string());
        }
        if !seen.insert(path.to_ascii_lowercase()) {
            return Err(SITE_UNSAFE_NAME.to_string());
        }
        if planned.len() == MAX_FILES {
            return Err(SITE_TOO_MANY_FILES.to_string());
        }
        planned.push(PlannedFile {
            index,
            name: path.to_string(),
        });
    }

    // `index.html` must sit at the root; exactly one wrapping top-level folder is stripped.
    let strip = if planned.iter().any(|f| f.name == "index.html") {
        None
    } else {
        let top = planned
            .first()
            .and_then(|f| f.name.split_once('/'))
            .map(|(top, _)| format!("{top}/"));
        match top {
            Some(top)
                if planned.iter().all(|f| f.name.starts_with(&top))
                    && planned.iter().any(|f| f.name == format!("{top}index.html")) =>
            {
                Some(top)
            }
            _ => return Err(SITE_NO_INDEX.to_string()),
        }
    };
    if let Some(top) = &strip {
        for file in &mut planned {
            file.name = file.name[top.len()..].to_string();
        }
    }
    if planned
        .iter()
        .any(|f| f.name.split('/').count() > MAX_DEPTH)
    {
        return Err(SITE_UNSAFE_NAME.to_string());
    }

    // Pass 2: unpack through a counted reader. The sizes in the ZIP header are never trusted, so a
    // bomb stops at the cap instead of filling memory.
    let mut files = Vec::with_capacity(planned.len());
    let mut total: u64 = 0;
    for file in planned {
        let mut entry = archive
            .by_index(file.index)
            .map_err(|_| SITE_UNREADABLE.to_string())?;
        let cap = MAX_FILE_BYTES.min(MAX_TOTAL_BYTES - total);
        let mut data = Vec::new();
        (&mut entry)
            .take(cap + 1)
            .read_to_end(&mut data)
            .map_err(|_| SITE_UNREADABLE.to_string())?;
        if data.len() as u64 > cap {
            return Err(SITE_TOO_BIG.to_string());
        }
        total += data.len() as u64;
        files.push((file.name, data));
    }
    Ok(ValidatedSite {
        files,
        total_bytes: total,
    })
}

fn static_regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static preview regex compiles")
}

static BASE_TAG: LazyLock<Regex> = LazyLock::new(|| static_regex(r"(?is)<base\b[^>]*>"));
static META_REFRESH: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r#"(?is)<meta\b[^>]*http-equiv\s*=\s*["']?refresh[^>]*>"#));
static LINK_TAG: LazyLock<Regex> = LazyLock::new(|| static_regex(r"(?is)<link\b[^>]*>"));
static IMG_TAG: LazyLock<Regex> = LazyLock::new(|| static_regex(r"(?is)<img\b[^>]*>"));
static REL_ATTR: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r#"(?is)\brel\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#));
static HREF_ATTR: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r#"(?is)\bhref\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#));
static SRC_ATTR: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r#"(?is)\bsrc\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#));
/// Attributes that load or navigate; a remote value is blanked.
static REF_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    static_regex(
        r#"(?is)\b(src|href|srcset|poster|action|formaction|data)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#,
    )
});
static CSS_URL: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r#"(?is)url\(\s*(?:"([^"]*)"|'([^']*)'|([^)\s"']*))\s*\)"#));
static CSS_IMPORT: LazyLock<Regex> = LazyLock::new(|| static_regex(r"(?is)@import\s+[^;]*;"));
static STYLE_CLOSE: LazyLock<Regex> = LazyLock::new(|| static_regex(r"(?i)</style"));
static EVENT_ATTR: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r#"(?is)\s+on[a-z]+\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+)"#));
static SCRIPT_SELF_CLOSED: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r"(?is)<script\b[^>]*/>"));
static SCRIPT_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r"(?is)<script\b[^>]*>.*?</script\s*>"));
static SCRIPT_REST: LazyLock<Regex> = LazyLock::new(|| static_regex(r"(?is)<script\b.*"));

/// First non-empty capture group of an attribute match.
fn attr_value(re: &Regex, tag: &str) -> Option<String> {
    let caps = re.captures(tag)?;
    (1..=3)
        .find_map(|i| caps.get(i))
        .map(|m| m.as_str().to_string())
}

/// True for values a browser would fetch from, or navigate to, somewhere else than the site.
/// Whitespace and control characters are dropped first because browsers ignore them in URLs.
fn is_remote_or_active(value: &str) -> bool {
    let v: String = value
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect::<String>()
        .to_ascii_lowercase();
    let mut chars = v.chars();
    let double_slash = matches!(
        (chars.next(), chars.next()),
        (Some('/' | '\\'), Some('/' | '\\'))
    );
    double_slash
        || ["http:", "https:", "ftp:", "javascript:", "vbscript:"]
            .iter()
            .any(|scheme| v.starts_with(scheme))
}

/// Finds a site file named by a local reference (`css/a.css`, `./a.css`, `/a.css?v=1`).
fn find_local<'a>(site: &'a ValidatedSite, reference: &str) -> Option<&'a [u8]> {
    if is_remote_or_active(reference) {
        return None;
    }
    let path = reference.split(['?', '#']).next().unwrap_or("");
    let mut path = path;
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    let path = path.trim_start_matches('/');
    site.files
        .iter()
        .find(|(name, _)| name == path)
        .map(|(_, data)| data.as_slice())
}

fn image_mime(name: &str) -> Option<&'static str> {
    match name.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "avif" => Some("image/avif"),
        "svg" => Some("image/svg+xml"),
        "ico" => Some("image/x-icon"),
        _ => None,
    }
}

/// `data:` URI for a local image reference, or `None` when it is not an image of this site.
fn image_data_uri(site: &ValidatedSite, reference: &str) -> Option<String> {
    use base64::Engine as _;
    let data = find_local(site, reference)?;
    let path = reference.split(['?', '#']).next().unwrap_or("");
    let mime = image_mime(path)?;
    Some(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(data)
    ))
}

/// Local images referenced by `url(...)` become `data:` URIs.
fn embed_css_images(css: &str, site: &ValidatedSite) -> String {
    CSS_URL
        .replace_all(css, |caps: &Captures| {
            let value = (1..=3).find_map(|i| caps.get(i)).map_or("", |m| m.as_str());
            match image_data_uri(site, value) {
                Some(uri) => format!("url(\"{uri}\")"),
                None => caps.get(0).map_or("", |m| m.as_str()).to_string(),
            }
        })
        .into_owned()
}

/// Drops remote `@import` statements and blanks remote `url(...)` references.
fn blank_remote_css(text: &str) -> String {
    let text = CSS_IMPORT.replace_all(text, |caps: &Captures| {
        let statement = caps.get(0).map_or("", |m| m.as_str());
        if statement.contains("//") || statement.to_ascii_lowercase().contains("http") {
            String::new()
        } else {
            statement.to_string()
        }
    });
    CSS_URL
        .replace_all(&text, |caps: &Captures| {
            let value = (1..=3).find_map(|i| caps.get(i)).map_or("", |m| m.as_str());
            if is_remote_or_active(value) {
                "url()".to_string()
            } else {
                caps.get(0).map_or("", |m| m.as_str()).to_string()
            }
        })
        .into_owned()
}

fn strip_scripts(html: &str) -> String {
    let mut text = html.to_string();
    // A removal can splice a new tag together (`<scr<script></script>ipt>`), so repeat until stable.
    loop {
        let step = SCRIPT_SELF_CLOSED.replace_all(&text, "");
        let step = SCRIPT_BLOCK.replace_all(&step, "");
        let step = SCRIPT_REST.replace_all(&step, "").into_owned();
        if step == text {
            return step;
        }
        text = step;
    }
}

/// Builds the HTML for the sandboxed preview frame from the site's `index.html`: the scripts and
/// the remote references the sanitiser recognises are removed, local CSS is inlined as `<style>`
/// and local images become `data:` URIs. The sanitiser is a set of patterns, not an HTML parser,
/// so it makes no promise about spellings it does not recognise. What keeps the preview from
/// running code or loading remote resources is the frame: it is rendered with an empty `sandbox`
/// attribute (no scripts, forms or same-origin access) under the app's CSP (`default-src 'self'`).
pub(crate) fn build_preview_srcdoc(site: &ValidatedSite) -> String {
    let Some((_, index)) = site.files.iter().find(|(name, _)| name == "index.html") else {
        return String::new();
    };
    let html = String::from_utf8_lossy(index).into_owned();
    let html = BASE_TAG.replace_all(&html, "");
    let html = META_REFRESH.replace_all(&html, "");

    // Local stylesheets become inline styles; other links are handled by the remote pass below.
    let html = LINK_TAG.replace_all(&html, |caps: &Captures| {
        let tag = caps.get(0).map_or("", |m| m.as_str());
        let is_stylesheet = attr_value(&REL_ATTR, tag)
            .is_some_and(|rel| rel.to_ascii_lowercase().contains("stylesheet"));
        let css = attr_value(&HREF_ATTR, tag)
            .filter(|_| is_stylesheet)
            .and_then(|href| find_local(site, &href));
        match css {
            Some(bytes) => {
                let css = embed_css_images(&String::from_utf8_lossy(bytes), site);
                format!(
                    "<style>{}</style>",
                    STYLE_CLOSE.replace_all(&css, r"<\/style")
                )
            }
            None => tag.to_string(),
        }
    });

    // Local images become data URIs.
    let html = IMG_TAG.replace_all(&html, |caps: &Captures| {
        let tag = caps.get(0).map_or("", |m| m.as_str());
        let replacement = SRC_ATTR.captures(tag).and_then(|c| {
            let value = (1..=3).find_map(|i| c.get(i))?;
            let uri = image_data_uri(site, value.as_str().trim())?;
            Some((value.range(), uri))
        });
        match replacement {
            Some((range, uri)) => format!("{}{}{}", &tag[..range.start], uri, &tag[range.end..]),
            None => tag.to_string(),
        }
    });

    // Remote values are blanked: the frame must not load or navigate anywhere outside the site.
    let html = REF_ATTR.replace_all(&html, |caps: &Captures| {
        let whole = caps.get(0).map_or("", |m| m.as_str());
        let value = (2..=4).find_map(|i| caps.get(i)).map_or("", |m| m.as_str());
        if is_remote_or_active(value) {
            format!("{}=\"\"", caps.get(1).map_or("", |m| m.as_str()))
        } else {
            whole.to_string()
        }
    });
    let html = blank_remote_css(&html);
    let html = EVENT_ATTR.replace_all(&html, "");

    // Last, so that nothing inlined above can bring a script back.
    strip_scripts(&html)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn file<'a>(site: &'a SiteFiles, name: &str) -> &'a str {
        let (_, bytes) = site
            .files
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("rendered site has no {name}"));
        std::str::from_utf8(bytes).expect("rendered text file is UTF-8")
    }

    fn asset_name(site: &SiteFiles, ext: &str) -> String {
        let folder = format!("{}/", site.answers.assets_dir);
        site.files
            .iter()
            .map(|(n, _)| n.clone())
            .find(|n| n.starts_with(&folder) && n.ends_with(ext))
            .unwrap_or_else(|| panic!("rendered site has no {folder}<name>{ext}"))
    }

    /// The hash at the end of an asset's name: `<folder>/<stem>.<hash>.css`.
    fn asset_hash<'a>(name: &'a str, ext: &str) -> &'a str {
        let stem = name.strip_suffix(ext).expect("the extension");
        &stem[stem.rfind(['.', '-']).expect("a joint") + 1..]
    }

    fn product(site: &SiteFiles) -> &str {
        between(file(site, "index.html"), "<h1>", "</h1>")
    }

    /// The version in the answer of the status address.
    fn version(site: &SiteFiles) -> &str {
        let body = &site.answers.health_json;
        body.split('"')
            .find(|part| part.split('.').count() == 3)
            .unwrap_or_else(|| panic!("no version in {body}"))
    }

    /// Every value of `<attribute>="…"` in a page.
    fn values_of(text: &str, attribute: &str) -> HashSet<String> {
        let pattern = Regex::new(&format!(r#"[\s"]{attribute}="([^"]+)""#)).expect("a pattern");
        pattern
            .captures_iter(text)
            .flat_map(|found| found[1].split(' ').map(str::to_string).collect::<Vec<_>>())
            .collect()
    }

    fn is_hex(s: &str, len: usize) -> bool {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
        let from = text.find(start).unwrap_or_else(|| panic!("no {start:?}")) + start.len();
        let to = from
            + text[from..]
                .find(end)
                .unwrap_or_else(|| panic!("no {end:?}"));
        &text[from..to]
    }

    #[test]
    fn render_emits_the_root_files_with_hashed_css_name() {
        let site = render_site(1);
        let names: HashSet<&str> = site.files.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains("index.html"), "index.html missing");
        assert!(names.contains("favicon.svg"), "favicon.svg missing");
        assert!(names.contains("robots.txt"), "robots.txt missing");
        let css = asset_name(&site, ".css");
        assert!(
            is_hex(asset_hash(&css, ".css"), 6),
            "css name must carry 6 hex characters: {css}"
        );
        assert_eq!(file(&site, "robots.txt"), "User-agent: *\nDisallow: /\n");
    }

    #[test]
    fn render_marker_is_twelve_hex_and_present_in_index() {
        for seed in 0..32u64 {
            let site = render_site(seed);
            assert!(is_hex(&site.marker, 12), "marker: {:?}", site.marker);
            let index = file(&site, "index.html");
            assert_eq!(index.matches(&site.marker).count(), 1, "seed {seed}");
        }
    }

    #[test]
    fn render_same_seed_is_byte_identical() {
        let a = render_site(1);
        let b = render_site(1);
        assert!(!a.files.is_empty(), "nothing was rendered");
        assert_eq!(a.files, b.files);
        assert_eq!(a.answers, b.answers);
        assert_eq!(a.marker, b.marker);
    }

    #[test]
    fn the_footer_names_the_year_of_the_install() {
        let page = render_site_in(3, 2031);
        let years = between(file(&page, "index.html"), "<footer>© ", " ·");
        assert!(years.ends_with("–2031"), "{years}");
        assert!(render_site(3).files != page.files);
    }

    #[test]
    fn render_different_seeds_change_index_and_css_name() {
        let a = render_site(1);
        let b = render_site(2);
        assert_ne!(file(&a, "index.html"), file(&b, "index.html"));
        assert_ne!(asset_name(&a, ".css"), asset_name(&b, ".css"));
    }

    #[test]
    fn render_varies_product_names_and_palettes_over_64_seeds() {
        let mut names = HashSet::new();
        let mut palettes = HashSet::new();
        for seed in 0..64u64 {
            let site = render_site(seed);
            names.insert(product(&site).to_string());
            let css = asset_name(&site, ".css");
            // The first variable of the style sheet is the background.
            palettes.insert(between(file(&site, &css), ": ", ";").trim().to_string());
        }
        assert!(
            names.len() >= 12,
            "only {} distinct product names",
            names.len()
        );
        assert!(
            palettes.len() >= 6,
            "only {} distinct palettes",
            palettes.len()
        );
    }

    #[test]
    fn render_never_contains_the_reference_name_or_version() {
        for seed in 0..64u64 {
            let site = render_site(seed);
            assert!(!site.files.is_empty(), "nothing was rendered");
            for (name, bytes) in &site.files {
                let text = String::from_utf8_lossy(bytes);
                assert!(!text.contains("Luna"), "seed {seed}: {name} contains Luna");
                assert!(
                    !text.contains("3.8.2"),
                    "seed {seed}: {name} contains 3.8.2"
                );
            }
            assert!(!site.answers.health_json.contains("3.8.2"));
        }
    }

    #[test]
    fn render_index_links_only_its_own_assets_and_names_the_product() {
        for seed in 0..32u64 {
            let site = render_site(seed);
            let index = file(&site, "index.html");
            let (css, js) = (asset_name(&site, ".css"), asset_name(&site, ".js"));
            let version = version(&site);
            assert!(
                index.contains(&format!("href=\"/{css}?v={version}\"")),
                "css link"
            );
            assert!(
                index.contains(&format!("src=\"/{js}?v={version}\"")),
                "js link"
            );
            assert_eq!(
                index.matches("<script src=").count(),
                1,
                "exactly one script tag"
            );
            let product = product(&site);
            assert!(!product.is_empty());
            assert!(between(index, "<title>", "</title>").contains(product));
        }
    }

    #[test]
    fn render_css_drops_the_template_note() {
        let site = render_site(3);
        let css = file(&site, &asset_name(&site, ".css"));
        assert!(
            css.starts_with(":root {"),
            "css starts with: {}",
            &css[..20]
        );
        assert!(!css.contains("decoy") && !css.contains("@note"));
    }

    /// Reads the `nth` pair `= [a, b]` of the rendered script: the loader's first, then the answer's.
    fn script_range(js: &str, nth: usize) -> (u64, u64) {
        let inner = js.split(" = [").nth(nth + 1).expect("a range");
        let inner = &inner[..inner.find(']').expect("end of the range")];
        let (lo, hi) = inner.split_once(',').expect("range has two numbers");
        (lo.trim().parse().unwrap(), hi.trim().parse().unwrap())
    }

    #[test]
    fn site_behaviour_emits_script_and_not_found_page() {
        let site = render_site(1);
        let js = asset_name(&site, ".js");
        assert!(
            is_hex(asset_hash(&js, ".js"), 6),
            "js name must carry 6 hex characters: {js}"
        );
        assert!(file(&site, "404.html").contains("<html"));
    }

    #[test]
    fn site_behaviour_delays_stay_in_the_reference_ranges() {
        for seed in 0..64u64 {
            let site = render_site(seed);
            let js = file(&site, &asset_name(&site, ".js"));
            let (lo, hi) = script_range(js, 0);
            assert!(
                450 <= lo && lo < hi && hi <= 950,
                "seed {seed}: loader {lo}..{hi}"
            );
            let (lo, hi) = script_range(js, 1);
            assert!(
                700 <= lo && lo < hi && hi <= 1300,
                "seed {seed}: answer {lo}..{hi}"
            );
        }
    }

    #[test]
    fn site_behaviour_signin_always_refuses_and_sends_an_empty_body() {
        let site = render_site(9);
        let js = file(&site, &asset_name(&site, ".js"));
        assert!(WRONG_TEXTS.iter().any(|text| js.contains(text)));
        let ask = format!("fetch(\"{}\"", site.answers.session_path);
        assert!(js.contains(&ask));
        assert!(js.contains("body: \"{}\""));
        let request = between(js, &ask, ".catch");
        assert!(
            !request.contains("value"),
            "typed values must not reach the request"
        );
        for sink in [
            "FormData",
            "JSON.stringify",
            "URLSearchParams",
            "sendBeacon",
            "localStorage",
            "XMLHttpRequest",
        ] {
            assert!(!js.contains(sink), "script must not use {sink}");
        }
    }

    #[test]
    fn site_behaviour_version_matches_health_footer_and_asset_queries() {
        let site = render_site(11);
        let version = version(&site);
        assert!(HEALTH_BODIES
            .iter()
            .any(|body| body.replace('@', version) == site.answers.health_json));
        let index = file(&site, "index.html");
        let product = product(&site);
        assert!(index.contains(&format!("{product} {version}</footer>")));
        let query = format!("?v={version}\"");
        assert_eq!(
            index.matches(&query).count(),
            2,
            "css and js links of index"
        );
        assert!(file(&site, "404.html").contains(&query));
    }

    #[test]
    fn site_behaviour_not_found_page_names_the_product_and_links_the_css() {
        let site = render_site(4);
        let page = file(&site, "404.html");
        assert!(between(page, "<title>", "</title>").contains(product(&site)));
        assert!(page.contains(&format!("href=\"/{}?v=", asset_name(&site, ".css"))));
        assert!(page.contains("<h1>404</h1>"));
    }

    #[test]
    fn site_behaviour_leaves_no_placeholder_in_any_file() {
        for seed in (0..64u64).chain([7, u64::MAX]) {
            let site = render_site(seed);
            assert_eq!(site.files.len(), 6, "seed {seed}: expected six files");
            for (name, bytes) in &site.files {
                assert!(
                    !String::from_utf8_lossy(bytes).contains("{{"),
                    "seed {seed}: {name} keeps a placeholder"
                );
            }
        }
    }

    #[test]
    fn site_behaviour_page_style_and_script_name_the_same_things() {
        let looked_up = Regex::new(r#"getElementById\("([^"]+)"\)"#).unwrap();
        let used = Regex::new(r"var\(--([a-z0-9]+)\)").unwrap();
        for seed in 0..64u64 {
            let site = render_site(seed);
            let index = file(&site, "index.html");
            let css = file(&site, &asset_name(&site, ".css"));
            let js = file(&site, &asset_name(&site, ".js"));
            let ids = values_of(index, "id");
            let asked: HashSet<String> = looked_up
                .captures_iter(js)
                .map(|found| found[1].to_string())
                .collect();
            assert_eq!(asked.len(), 8, "seed {seed}");
            assert!(asked.is_subset(&ids), "seed {seed}: {asked:?} in {ids:?}");
            let labelled = values_of(index, "for");
            assert!(
                labelled.len() == 2 && labelled.is_subset(&ids),
                "seed {seed}"
            );
            for page in [index, file(&site, "404.html")] {
                for class in values_of(page, "class") {
                    assert!(css.contains(&format!(".{class}")), "seed {seed}: {class}");
                }
            }
            for name in used.captures_iter(css) {
                assert!(css.contains(&format!("--{}: ", &name[1])), "seed {seed}");
            }
            assert!(js.contains(&format!("fetch(\"{}\"", site.answers.health_path)));
        }
    }

    /// What a scanner could look for after it has seen the page of one server.
    #[test]
    fn site_behaviour_no_name_text_or_address_is_the_same_on_every_server() {
        let texts = Regex::new(r">\s*([^<>\s][^<>]*?)\s*<").unwrap();
        let quoted = Regex::new(r#""([^"]*)""#).unwrap();
        let mut common: Option<HashSet<String>> = None;
        let mut layouts = HashSet::new();
        for seed in 0..64u64 {
            let site = render_site(seed);
            let index = file(&site, "index.html");
            let mut marks = HashSet::new();
            for attribute in ["id", "class", "name", "src", "href"] {
                marks.extend(values_of(index, attribute));
            }
            marks.extend(texts.captures_iter(index).map(|found| found[1].to_string()));
            let js = file(&site, &asset_name(&site, ".js"));
            marks.extend(quoted.captures_iter(js).map(|found| found[1].to_string()));
            marks.remove("");
            let answers = &site.answers;
            marks.extend([
                answers.health_path.to_string(),
                answers.health_json.clone(),
                answers.session_path.to_string(),
                answers.refused_json.to_string(),
                answers.method_json.to_string(),
                format!("/{}/", answers.assets_dir),
            ]);
            layouts.insert((index.lines().count() > 1, index.contains("\n  <")));
            common = Some(match common {
                None => marks,
                Some(before) => before.intersection(&marks).cloned().collect(),
            });
        }
        let mut common: Vec<String> = common.expect("some pages").into_iter().collect();
        common.sort();
        // Only what any sign-in page has.
        assert_eq!(
            common,
            [
                "#",
                "/favicon.svg",
                "Content-Type",
                "POST",
                "application/json",
                "click",
                "no-store",
                "robots",
                "submit",
                "use strict",
                "viewport",
                "{}",
                "Пароль",
            ]
        );
        assert_eq!(layouts.len(), 3, "indented, flat and on one line");
    }

    #[test]
    fn site_behaviour_every_address_is_a_plain_path() {
        for path in HEALTH_PATHS.iter().chain(SESSION_PATHS) {
            assert!(path.starts_with('/') && !path.ends_with('/'), "{path}");
            assert!(
                path.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"/-".contains(&b)),
                "{path}"
            );
            for folder in ASSET_DIRS {
                assert!(!path.starts_with(&format!("/{folder}/")), "{path}");
            }
        }
        assert!(HEALTH_PATHS
            .iter()
            .all(|path| !SESSION_PATHS.contains(path)));
    }

    /// Writes some pages with the settings of their page server, to be looked at in a browser:
    /// `TT_SITE_DUMP_DIR=<dir> … --ignored dump_pages_for_a_look`.
    #[test]
    #[ignore = "writes files for a look at the pages"]
    fn dump_pages_for_a_look() {
        let dir = std::path::PathBuf::from(std::env::var("TT_SITE_DUMP_DIR").expect("a folder"));
        for seed in 1..=4u64 {
            let site = render_site(seed);
            let root = dir.join(seed.to_string());
            for (name, bytes) in &site.files {
                let path = root.join("site").join(name);
                std::fs::create_dir_all(path.parent().expect("a parent")).expect("a folder");
                std::fs::write(path, bytes).expect("a file");
            }
            let conf = crate::ssh::server::server_camouflage::render_nginx_conf(
                &crate::ssh::server::server_camouflage::SiteConf::Builtin(site.answers),
                8080,
            );
            std::fs::write(root.join("site.conf"), conf).expect("the settings");
        }
    }

    // ---- D-16: the user's own site ----

    use std::io::Write;

    const INDEX: &[u8] = b"<!doctype html><html><body>hi</body></html>";

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    struct Raw<'a> {
        name: &'a str,
        data: &'a [u8],
        flags: u16,
        unix_mode: Option<u32>,
    }

    fn raw<'a>(name: &'a str, data: &'a [u8]) -> Raw<'a> {
        Raw {
            name,
            data,
            flags: 0,
            unix_mode: None,
        }
    }

    /// Hand-built stored ZIP, so a test can state any name, flag or mode a hostile archive may use.
    fn raw_zip(entries: &[Raw]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for e in entries {
            let offset = out.len() as u32;
            let crc = crc32(e.data);
            let name = e.name.as_bytes();
            out.extend(0x0403_4b50u32.to_le_bytes());
            out.extend(20u16.to_le_bytes());
            out.extend(e.flags.to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend(33u16.to_le_bytes());
            out.extend(crc.to_le_bytes());
            out.extend((e.data.len() as u32).to_le_bytes());
            out.extend((e.data.len() as u32).to_le_bytes());
            out.extend((name.len() as u16).to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend(name);
            out.extend(e.data);

            central.extend(0x0201_4b50u32.to_le_bytes());
            let made_by: u16 = if e.unix_mode.is_some() {
                (3 << 8) | 20
            } else {
                20
            };
            central.extend(made_by.to_le_bytes());
            central.extend(20u16.to_le_bytes());
            central.extend(e.flags.to_le_bytes());
            central.extend(0u16.to_le_bytes());
            central.extend(0u16.to_le_bytes());
            central.extend(33u16.to_le_bytes());
            central.extend(crc.to_le_bytes());
            central.extend((e.data.len() as u32).to_le_bytes());
            central.extend((e.data.len() as u32).to_le_bytes());
            central.extend((name.len() as u16).to_le_bytes());
            central.extend(0u16.to_le_bytes());
            central.extend(0u16.to_le_bytes());
            central.extend(0u16.to_le_bytes());
            central.extend(0u16.to_le_bytes());
            central.extend((e.unix_mode.unwrap_or(0) << 16).to_le_bytes());
            central.extend(offset.to_le_bytes());
            central.extend(name);
        }
        let central_offset = out.len() as u32;
        out.extend(&central);
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend((entries.len() as u16).to_le_bytes());
        out.extend((entries.len() as u16).to_le_bytes());
        out.extend((central.len() as u32).to_le_bytes());
        out.extend(central_offset.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out
    }

    /// Deflated ZIP written by the crate: tiny on the wire, huge once unpacked.
    fn deflated_zip(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn names(site: &ValidatedSite) -> Vec<&str> {
        site.files.iter().map(|(n, _)| n.as_str()).collect()
    }

    fn rejected(bytes: &[u8]) -> String {
        match validate_site_upload(bytes) {
            Ok(_) => panic!("upload was accepted"),
            Err(code) => code,
        }
    }

    #[test]
    fn upload_single_html_file_is_stored_as_index() {
        let mut page = b"<!DOCTYPE html><html><body>".to_vec();
        page.resize(1024, b' ');
        page.extend(b"</body></html>");
        let site = validate_site_upload(&page).expect("one html file is accepted");
        assert_eq!(names(&site), ["index.html"]);
        assert_eq!(site.files[0].1, page);
        assert_eq!(site.total_bytes, page.len() as u64);
    }

    #[test]
    fn upload_single_file_must_look_like_html() {
        assert_eq!(rejected(b"just some text"), "SITE_FORBIDDEN_TYPE");
        assert_eq!(rejected(&[0xFF, 0xFE, 0x00, 0x01]), "SITE_FORBIDDEN_TYPE");
        assert!(validate_site_upload(b"<HTML><body></body></HTML>").is_ok());
    }

    #[test]
    fn upload_zip_with_root_index_keeps_names() {
        let zip = raw_zip(&[raw("index.html", INDEX), raw("css/a.css", b"p{}")]);
        let site = validate_site_upload(&zip).expect("plain site zip");
        assert_eq!(names(&site), ["index.html", "css/a.css"]);
        assert_eq!(site.total_bytes, (INDEX.len() + 3) as u64);
    }

    #[test]
    fn upload_zip_strips_one_wrapping_folder() {
        let zip = raw_zip(&[raw("site/index.html", INDEX), raw("site/css/a.css", b"p{}")]);
        let site = validate_site_upload(&zip).expect("wrapped site zip");
        assert_eq!(names(&site), ["index.html", "css/a.css"]);
    }

    #[test]
    fn upload_zip_accepts_deflated_entries() {
        let zip = deflated_zip(&[("index.html", INDEX.to_vec())]);
        let site = validate_site_upload(&zip).expect("deflated entry");
        assert_eq!(site.files[0].1, INDEX);
    }

    #[test]
    fn upload_zip_rejects_unsafe_names_with_one_fixed_code() {
        let long = format!("{}.html", "a".repeat(65));
        let bad = [
            "../x.html",
            "/abs.html",
            "a/.git/x.txt",
            "a\\b.html",
            "bad name.html",
            ".env.txt",
            "a//b.html",
            long.as_str(),
        ];
        for name in bad {
            let zip = raw_zip(&[raw("index.html", INDEX), raw(name, b"x")]);
            assert_eq!(rejected(&zip), "SITE_UNSAFE_NAME", "name {name:?}");
        }
    }

    #[test]
    fn upload_zip_rejects_symlink_entry() {
        let link = Raw {
            name: "go.html",
            data: b"index.html",
            flags: 0,
            unix_mode: Some(0o120777),
        };
        let zip = raw_zip(&[raw("index.html", INDEX), link]);
        assert_eq!(rejected(&zip), "SITE_UNSAFE_NAME");
    }

    #[test]
    fn upload_zip_rejects_encrypted_entry() {
        let secret = Raw {
            name: "s.html",
            data: b"0123456789ab",
            flags: 1,
            unix_mode: None,
        };
        let zip = raw_zip(&[raw("index.html", INDEX), secret]);
        assert_eq!(rejected(&zip), "SITE_UNSAFE_NAME");
    }

    #[test]
    fn upload_zip_rejects_server_side_and_unknown_types() {
        for name in [
            "shell.php",
            "x.cgi",
            "run.sh",
            "a.exe",
            "A.PHP",
            "x.html.php",
            "README",
        ] {
            let zip = raw_zip(&[raw("index.html", INDEX), raw(name, b"x")]);
            assert_eq!(rejected(&zip), "SITE_FORBIDDEN_TYPE", "name {name:?}");
        }
    }

    #[test]
    fn upload_zip_without_root_index_is_refused() {
        assert_eq!(
            rejected(&raw_zip(&[raw("css/a.css", b"p{}")])),
            "SITE_NO_INDEX"
        );
        let two_folders = raw_zip(&[raw("a/index.html", INDEX), raw("b/x.css", b"p{}")]);
        assert_eq!(rejected(&two_folders), "SITE_NO_INDEX");
        assert_eq!(
            rejected(&raw_zip(&[raw("site/page.html", INDEX)])),
            "SITE_NO_INDEX"
        );
    }

    #[test]
    fn upload_zip_rejects_case_insensitive_duplicates() {
        let zip = raw_zip(&[raw("index.html", INDEX), raw("Index.html", INDEX)]);
        assert_eq!(rejected(&zip), "SITE_UNSAFE_NAME");
    }

    #[test]
    fn upload_size_gate_accepts_exactly_ten_mebibytes_and_refuses_one_byte_more() {
        let mut page = b"<html>".to_vec();
        page.resize(10_485_760, b' ');
        assert_eq!(
            validate_site_upload(&page)
                .expect("exactly the cap")
                .total_bytes,
            10_485_760
        );
        page.push(b' ');
        assert_eq!(rejected(&page), "SITE_TOO_BIG");
        let mut zip = b"PK\x03\x04".to_vec();
        zip.resize(10_485_761, 0);
        assert_eq!(rejected(&zip), "SITE_TOO_BIG");
    }

    #[test]
    fn upload_file_count_accepts_300_and_refuses_301() {
        let extra: Vec<String> = (0..300).map(|i| format!("f{i}.css")).collect();
        let build = |files: usize| {
            let mut entries = vec![raw("index.html", INDEX)];
            entries.extend(extra.iter().take(files - 1).map(|n| raw(n, b"p{}")));
            raw_zip(&entries)
        };
        let site = validate_site_upload(&build(300)).expect("300 files");
        assert_eq!(site.files.len(), 300);
        assert_eq!(rejected(&build(301)), "SITE_TOO_MANY_FILES");
    }

    #[test]
    fn upload_depth_accepts_six_segments_and_refuses_seven() {
        let ok = raw_zip(&[raw("index.html", INDEX), raw("a/b/c/d/e/f.css", b"p{}")]);
        assert!(validate_site_upload(&ok).is_ok());
        let deep = raw_zip(&[raw("index.html", INDEX), raw("a/b/c/d/e/f/g.css", b"p{}")]);
        assert_eq!(rejected(&deep), "SITE_UNSAFE_NAME");
    }

    #[test]
    fn upload_zip_bomb_stops_at_the_per_file_cap() {
        let at_cap = deflated_zip(&[("index.html", vec![b' '; 10_485_760])]);
        assert!(at_cap.len() < 100_000, "the bomb must be small on the wire");
        assert_eq!(
            validate_site_upload(&at_cap)
                .expect("exactly the cap")
                .total_bytes,
            10_485_760
        );
        let over = deflated_zip(&[("index.html", vec![b' '; 10_485_761])]);
        assert_eq!(rejected(&over), "SITE_TOO_BIG");
    }

    #[test]
    fn upload_zip_total_unpacked_size_is_capped_at_30_mebibytes() {
        let full = vec![b' '; 10_485_760];
        let three = deflated_zip(&[
            ("index.html", full.clone()),
            ("a.css", full.clone()),
            ("b.css", full.clone()),
        ]);
        assert_eq!(
            validate_site_upload(&three)
                .expect("exactly 30 MiB")
                .total_bytes,
            31_457_280
        );
        let four = deflated_zip(&[
            ("index.html", full.clone()),
            ("a.css", full.clone()),
            ("b.css", full),
            ("c.css", b"x".to_vec()),
        ]);
        assert_eq!(rejected(&four), "SITE_TOO_BIG");
    }

    #[test]
    fn upload_random_bytes_after_zip_magic_are_unreadable() {
        let mut junk = b"PK\x03\x04".to_vec();
        junk.extend((0..200u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8));
        assert_eq!(rejected(&junk), "SITE_UNREADABLE");
    }

    // ---- D-16: the sanitised preview (the guarantee is the empty-sandbox frame under the app CSP) ----

    fn site_of(files: &[(&str, &[u8])]) -> ValidatedSite {
        ValidatedSite {
            total_bytes: files.iter().map(|(_, d)| d.len() as u64).sum(),
            files: files
                .iter()
                .map(|(n, d)| (n.to_string(), d.to_vec()))
                .collect(),
        }
    }

    #[test]
    fn preview_removes_scripts_inlines_css_and_embeds_images() {
        let index = "<html><head><link rel=\"stylesheet\" href=\"css/a.css\"></head><body>\
            <img src=\"i.png\"><script src=\"a.js\"></script><script>alert(1)</script></body></html>";
        let site = site_of(&[
            ("index.html", index.as_bytes()),
            ("css/a.css", b"body{color:red}"),
            ("a.js", b"alert(2)"),
            ("i.png", &[0x89, b'P', b'N', b'G']),
        ]);
        let html = build_preview_srcdoc(&site);
        assert!(!html.to_ascii_lowercase().contains("<script"), "{html}");
        assert!(!html.contains("alert"), "{html}");
        assert!(html.contains("<style>body{color:red}</style>"), "{html}");
        assert!(
            html.contains("<img src=\"data:image/png;base64,iVBORw=="),
            "{html}"
        );
        assert!(
            !html.contains("http://") && !html.contains("https://"),
            "{html}"
        );
    }

    #[test]
    fn preview_doc_claims_only_what_the_sanitiser_and_the_frame_guarantee() {
        // CAM-WR-10 stays deferred: the regex sanitiser removes what it recognises, and the
        // empty-sandbox frame under the app CSP is the guarantee. The comment must say so.
        let src = include_str!("camouflage_site.rs").replace("\r\n", "\n");
        let start = src
            .find("/// Builds the HTML for the sandboxed")
            .expect("doc comment");
        let end = src[start..]
            .find("pub(crate) fn build_preview_srcdoc(")
            .expect("signature")
            + start;
        // One line of prose per comment, so a claim split over two lines is still seen.
        let doc = src[start..end].replace("\n/// ", " ");
        assert!(!doc.contains("nothing points at a remote"), "{doc}");
        assert!(doc.contains("sandbox"), "{doc}");
        assert!(doc.contains("CSP"), "{doc}");
        assert!(doc.contains("recognises"), "{doc}");
    }

    #[test]
    fn preview_removes_unterminated_and_self_closed_scripts() {
        let site = site_of(&[("index.html", b"<p>a</p><SCRIPT src=x />b<script>evil(")]);
        let html = build_preview_srcdoc(&site);
        assert!(!html.to_ascii_lowercase().contains("<script"), "{html}");
        assert!(html.contains("<p>a</p>"), "{html}");
    }

    #[test]
    fn preview_drops_the_remote_references_it_recognises() {
        let index = "<html><head><link rel=\"stylesheet\" href=\"https://cdn.example/x.css\"></head>\
            <body style=\"background:url(https://e.example/b.png)\"><img src=\"http://e.example/i.png\">\
            <a href=\"//e.example/\">go</a><a href=\"page.html\">local</a>\
            <base href=\"https://e.example/\"><meta http-equiv=\"refresh\" content=\"0;url=https://e.example/\">\
            <p onclick=\"steal()\">text</p></body></html>";
        let html = build_preview_srcdoc(&site_of(&[("index.html", index.as_bytes())]));
        assert!(
            !html.contains("http://") && !html.contains("https://"),
            "{html}"
        );
        assert!(!html.contains("//e.example"), "{html}");
        assert!(
            !html.contains("onclick") && !html.contains("<base"),
            "{html}"
        );
        assert!(
            html.contains("href=\"page.html\""),
            "local links stay: {html}"
        );
    }

    #[test]
    fn preview_inlines_only_files_that_exist_in_the_site() {
        let index = "<link rel=\"stylesheet\" href=\"missing.css\"><img src=\"gone.png\">";
        let html = build_preview_srcdoc(&site_of(&[("index.html", index.as_bytes())]));
        assert!(
            html.contains("href=\"missing.css\"") && html.contains("src=\"gone.png\""),
            "{html}"
        );
        assert!(!html.contains("<style>"), "{html}");
    }

    #[test]
    fn preview_inlined_css_cannot_close_its_style_tag() {
        let index = "<link rel=\"stylesheet\" href=\"a.css\">";
        let css = b"p{}</style><script>evil()</script>";
        let html = build_preview_srcdoc(&site_of(&[
            ("index.html", index.as_bytes()),
            ("a.css", css),
        ]));
        assert!(!html.to_ascii_lowercase().contains("<script"), "{html}");
        assert_eq!(
            html.to_ascii_lowercase().matches("</style").count(),
            1,
            "{html}"
        );
    }

    #[test]
    fn preview_script_removal_cannot_splice_a_new_script_tag() {
        let site = site_of(&[(
            "index.html",
            b"<scr<script></script>ipt>evil()</scr<script></script>ipt>",
        )]);
        let html = build_preview_srcdoc(&site);
        assert!(!html.to_ascii_lowercase().contains("<script"), "{html}");
    }

    #[test]
    fn preview_embeds_images_referenced_from_inlined_css() {
        let index = "<link rel=\"stylesheet\" href=\"a.css\">";
        let css = b"body{background:url(bg.png)} .x{background:url('https://e.example/x.png')}";
        let html = build_preview_srcdoc(&site_of(&[
            ("index.html", index.as_bytes()),
            ("a.css", css),
            ("bg.png", &[0x89, b'P', b'N', b'G']),
        ]));
        assert!(
            html.contains("url(\"data:image/png;base64,iVBORw==\")"),
            "{html}"
        );
        assert!(!html.contains("https://"), "{html}");
    }
}
