//! Окно «Документ» — «Кофис», этап 2: замена Word на Rust.
//!
//! Дочерний модуль `app` по той же причине, что `sheets` и `fs_explorer`:
//! окно висит на `impl VanguardOSApp` и трогает приватные поля `self.document`
//! и `self.windows`, а помощники — свободные функции с `&mut Document`,
//! потому что окно вызывает их внутри `VanguardWindow::show`, где `&mut self`
//! занят рисованием самого окна.
//!
//! Хранение — текст с markdown-подмножеством (`#`/`**`/`*`), это и есть формат
//! документа; движок разбора/записи живёт в lib (`core::doc`), здесь только
//! отрисовка и кнопки.
//!
//! # Решения, которые стоит знать до правок
//!
//! - **egui 0.28 не умеет rich-редактирование.** Окно — один `TextEdit::multiline`
//!   с кастомным `layouter`'ом: тот собирает `LayoutJob` с секциями, где
//!   маркеры нарисованы приглушённо, заголовки — крупнее и жирнее. Это
//!   единственный способ показать форматирование, сохраняя нормальный редактор
//!   с курсором, выделением, вставкой и отменой.
//! - **Галея обязана в точности воспроизводить исходный текст**, включая сами
//!   маркеры. egui считает позиции курсора по символам галеи; если layouter
//!   съест `**`, курсор поедет на два символа в каждой строке с жирным.
//!   Поэтому [`doc_layout_job`] добавляет в job **каждый байт** исходника
//!   ровно один раз и по порядку — маркеры просто рисуются другим форматом.
//! - **Жирность — отдельной гарнитурой.** У `TextFormat` в этой версии egui
//!   есть `italics`, но поля `bold` нет (в epaint это TODO) — жирный шрифт
//!   задаётся семейством `FontFamily::Name("strong")`, которое регистрируется
//!   в `app.rs` (`VanguardOSApp::new`). egui **падает** на непривязанном
//!   `FontFamily::Name`, так что фолбэк там обязателен и сделан.
//! - **Выделение в индексах СИМВОЛОВ, а не байтов.** `cursor_range` отдаёт
//!   `as_sorted_char_range()` — char-индексы; для срезов текста они
//!   конвертируются через [`char_to_byte`], иначе кириллица (2 байта на
//!   символ) съест правку.
//! - **Прокрутка наружная**: `TextEdit` сам не скроллится, а высота его галеи —
//!   это высота всего текста. Текст лежит в `ScrollArea::vertical`, иначе окно
//!   росло бы на всю строку документа.
//! - **Файлы читаются синхронно, из оболочки** (не через ядро, как «Файлы»):
//!   движок docx живёт в этом процессе, IPC был бы лишним кругом; лимит —
//!   [`doc::MAX_DOC_BYTES`]. Читается только по клику.

use std::ops::Range;
use std::path::Path;

use eframe::egui;

use super::*;
use vanguard_os_lib::core::doc;

// ─────────────────────────────── геометрия ────────────────────────────────

/// Кегль обычного текста.
const BODY_PT: f32 = 15.0;
/// Кегли заголовков: 1-й уровень — крупно, дальше тише.
const HEAD_PT: [f32; 3] = [22.0, 18.0, 16.0];
/// Сколько строк текста видно без прокрутки.
const VISIBLE_ROWS: usize = 22;

/// Цвета — тёмная тема приложения.
const TXT_FG: egui::Color32 = egui::Color32::from_gray(215);
/// Маркеры (`**`, `*`, `#`) и префиксы заголовков: видно, но не мешает читать.
const MARK_FG: egui::Color32 = egui::Color32::from_gray(105);
const ERR_FG: egui::Color32 = egui::Color32::from_rgb(255, 96, 96);

// ─────────────────────────────── состояние ────────────────────────────────

/// Состояние окна «Документ»: текст документа плюс то, что живёт только на экране.
pub struct Document {
    /// Весь документ — текст с markdown-подмножеством (см. `core::doc`).
    text: String,
    /// Путь к файлу. Нативных диалогов в приложении нет — путь печатают руками.
    file_path: String,
    /// Строка состояния внизу окна (последний текст операции с файлом).
    status: String,
    /// Выделение прошлого кадра в **символьных** индексах — по нему работают
    /// кнопки форматирования, потому что к моменту их клика TextEdit ещё не
    /// отрисован в этом кадре.
    sel: Range<usize>,
    /// Куда поставить курсор после следующего show(): панель кнопок меняет
    /// текст ДО отрисовки текстового поля, и курсор надо вернуть на место.
    cursor_fix: Option<Range<usize>>,
}

impl Document {
    pub fn new() -> Self {
        Self {
            text: String::from(
                "# Документ\n\
                 Это **жирный** текст, а это *курсив*. Строка начинается с `# ` — это заголовок.\n\
                 \n\
                 Нажмите кнопки Ж/К/З1..З3 над текстом, чтобы выделить курсором фрагмент и оформить его.\n\
                 Формат сохраняется в настоящий `.docx` (Файл → Сохранить).",
            ),
            file_path: String::new(),
            status: String::from(
                "Готово. Заголовки — «# » в начале строки, жирный — **текст**, курсив — *текст*.",
            ),
            sel: 0..0,
            cursor_fix: None,
        }
    }
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

impl VanguardOSApp {
    /// Окно «Документ». Своих глобальных клавиш нет — весь ввод идёт в TextEdit,
    /// поэтому порядок относительно терминала не критичен (в отличие от «Таблицы»).
    pub(super) fn draw_document_window(&mut self, ctx: &egui::Context) {
        self.windows.document.show(ctx, |ui| {
            // Захват только `self.document`: `self.windows.document` уже занят
            // вызовом show — тот же приём, что у draw_sheets_window.
            document_ui(ui, ctx, &mut self.document);
        });
    }
}

// ─────────────────────────────── отрисовка ────────────────────────────────

/// Тело окна: панель файлов → панель форматирования → текст → статус.
///
/// Панель кнопок рисуется **до** TextEdit и меняет текст сразу, так что
/// отрисовка ниже уже показывает результат клика в том же кадре.
fn document_ui(ui: &mut egui::Ui, ctx: &egui::Context, d: &mut Document) {
    // ── Панель файлов: путь печатают руками, нативных диалогов нет ──
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut d.file_path)
                .hint_text("путь: док.docx / док.md / док.txt")
                .desired_width(280.0),
        );
        if ui.button("Открыть").clicked() {
            doc_open(d);
        }
        if ui.button("Сохранить").clicked() {
            doc_save(d);
        }
        if ui.button("Новый").clicked() {
            doc_new(d);
        }
    });
    ui.separator();

    // ── Панель форматирования: работает по выделению прошлого кадра ──
    ui.horizontal(|ui| {
        if ui.button("Ж").on_hover_text("жирный (выделите текст курсором)").clicked() {
            toggle_marker(d, "**");
        }
        if ui.button("К").on_hover_text("курсив").clicked() {
            toggle_marker(d, "*");
        }
        ui.separator();
        for (i, label) in ["З1", "З2", "З3"].iter().enumerate() {
            if ui
                .button(*label)
                .on_hover_text(format!("заголовок {} уровня — действует на всю строку", i + 1))
                .clicked()
            {
                set_heading(d, i as u8 + 1);
            }
        }
        // Подсказка по текущему выделению: иначе непонятно, что именно изменится.
        let (s0, s1) = (d.sel.start.min(d.text.len()), d.sel.end.min(d.text.len()));
        if s1 > s0 {
            ui.label(
                egui::RichText::new(format!("выделено: {} симв.", s1 - s0))
                    .size(12.0)
                    .color(MARK_FG),
            );
        }
    });

    // ── Текст документа ──
    // Высота считается от числа строк, а не от галеи: TextEdit сам не скроллится
    // и рос бы на весь документ (см. шапку модуля).
    let row_h = ui.text_style_height(&egui::TextStyle::Body);
    let mut layouter = |ui: &egui::Ui, text: &str, wrap_width: f32| {
        let mut job = doc_layout_job(text);
        job.wrap.max_width = wrap_width;
        ui.fonts(|f| f.layout_job(job))
    };
    egui::ScrollArea::vertical()
        .id_source("doc_vscroll")
        .auto_shrink([false, false])
        .max_height(row_h * VISIBLE_ROWS as f32)
        .show(ui, |ui| {
            let out = egui::TextEdit::multiline(&mut d.text)
                .id(egui::Id::new("doc_text"))
                .hint_text("начните печатать…")
                .desired_width(f32::INFINITY)
                .layouter(&mut layouter)
                .show(ui);
            // Выделение запоминаем ПОСЛЕ show(): кнопки выше читают его в
            // следующем кадре, когда egui уже посчитал курсор по новой галее.
            if let Some(cr) = out.cursor_range {
                d.sel = cr.as_sorted_char_range();
            }
        });

    // ── Курсор после правки панелью кнопок ──
    // Текст уже перерисован выше, теперь возвращаем курсор на новое место.
    if let Some(r) = d.cursor_fix.take() {
        let a = char_to_byte(&d.text, r.start);
        let b = char_to_byte(&d.text, r.end);
        let (ca, cb) = (byte_to_char(&d.text, a), byte_to_char(&d.text, b));
        if let Some(mut state) = egui::TextEdit::load_state(ctx, egui::Id::new("doc_text")) {
            state.cursor = egui::text::CCursorRange::two(
                egui::text::CCursor::new(ca),
                egui::text::CCursor::new(cb),
            )
            .into();
            state.store(ctx, egui::Id::new("doc_text"));
        }
    }

    // ── Статус ──
    let err = d.status.starts_with("Ошибка");
    let words = d.text.split_whitespace().count();
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(&d.status)
                .size(12.0)
                .color(if err { ERR_FG } else { TXT_FG }),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(format!("{words} слов · {} симв.", d.text.chars().count()))
                    .size(12.0)
                    .color(MARK_FG),
            );
        });
    });
}

// ─────────────────────────── отрисовка текста ─────────────────────────────

/// Собирает `LayoutJob` для всего документа: заголовки крупнее, маркеры
/// приглушены, жирный — отдельной гарнитурой.
///
/// Инвариант: каждый байт `text` попадает в job ровно один раз и по порядку —
/// иначе поедут позиции курсора (см. шапку модуля).
fn doc_layout_job(text: &str) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    // egui иначе сам переносит строки по \n, и наши секции разъедутся.
    job.break_on_newline = true;

    let body = egui::FontId::proportional(BODY_PT);
    let plain = egui::TextFormat {
        font_id: body.clone(),
        color: TXT_FG,
        ..Default::default()
    };

    for (n, line) in text.split('\n').enumerate() {
        if n > 0 {
            // Перенос строки — тоже секция: без неё галея потеряла бы байт.
            job.append("\n", 0.0, plain.clone());
        }

        // ── Заголовок: префикс `# ` показываем приглушённым, тело — крупно ──
        let hashes = line.bytes().take_while(|&b| b == b'#').count();
        let is_head = hashes > 0 && hashes <= 6 && line.as_bytes().get(hashes) == Some(&b' ');
        let (head_font, rest) = if is_head {
            let lvl = (hashes.min(3) - 1) as usize;
            let font = egui::FontId::new(
                HEAD_PT[lvl],
                // `FontFamily::Name("strong")` привязан в app.rs; на непривязанном
                // egui падает, фолбэк — там же.
                egui::FontFamily::Name("strong".into()),
            );
            job.append(&line[..hashes + 1], 0.0, egui::TextFormat {
                font_id: font.clone(),
                color: MARK_FG,
                ..Default::default()
            });
            (font, &line[hashes + 1..])
        } else {
            (body.clone(), line)
        };

        // ── Инлайн-разметка: маркеры своим форматом, текст — жирным/курсивом ──
        let bytes = rest.as_bytes();
        let (mut bold, mut italic) = (false, false);
        let (mut seg, mut i) = (0usize, 0usize);
        while i < bytes.len() {
            // `**` — двойная звезда, приоритет над одиночной (как в core::doc).
            let mlen = if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                2
            } else if bytes[i] == b'*' {
                1
            } else {
                0
            };
            if mlen == 0 {
                i += 1;
                continue;
            }
            if i > seg {
                job.append(&rest[seg..i], 0.0, inline_fmt(&head_font, bold, italic));
            }
            job.append(&rest[i..i + mlen], 0.0, egui::TextFormat {
                font_id: head_font.clone(),
                color: MARK_FG,
                ..Default::default()
            });
            if mlen == 2 {
                bold = !bold;
            } else {
                italic = !italic;
            }
            i += mlen;
            seg = i;
        }
        if rest.len() > seg {
            job.append(&rest[seg..], 0.0, inline_fmt(&head_font, bold, italic));
        }
    }
    job
}

/// Формат текстового участка: жирный — гарнитурой «strong», курсив — наклоном
/// глифов (в этой версии egui это поле `italics` есть, а `bold` — нет).
fn inline_fmt(font: &egui::FontId, bold: bool, italic: bool) -> egui::TextFormat {
    egui::TextFormat {
        font_id: if bold {
            egui::FontId::new(font.size, egui::FontFamily::Name("strong".into()))
        } else {
            font.clone()
        },
        color: TXT_FG,
        italics: italic,
        ..Default::default()
    }
}

// ─────────────────────────── правка разметки ──────────────────────────────

/// Индекс символа → индекс байта (курсор egui считает в символах, срезы — в байтах).
fn char_to_byte(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(s.len())
}

/// Индекс байта → индекс символа (обратная операция, для возврата курсора).
fn byte_to_char(s: &str, bi: usize) -> usize {
    s[..bi.min(s.len())].chars().count()
}

/// Границы строки, содержащей байтовый индекс `at`: (начало, конец без `\n`).
fn line_bounds(text: &str, at: usize) -> Range<usize> {
    let at = at.min(text.len());
    let start = text[..at].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let end = text[at..].find('\n').map(|i| at + i).unwrap_or(text.len());
    start..end
}

/// Оборачивает выделение в маркер (или снимает его, если уже обёрнуто).
///
/// Пустое выделение — вставляет пару маркеров и ставит курсор между ними.
fn toggle_marker(d: &mut Document, marker: &str) {
    let m = marker.len(); // маркеры ASCII — байты = символы
    let (b0, b1) = (
        char_to_byte(&d.text, d.sel.start),
        char_to_byte(&d.text, d.sel.end),
    );
    let new = if b1 > b0
        && (b1 - b0) >= 2 * m
        && d.text[b0..].starts_with(marker)
        && d.text[..b1].ends_with(marker)
    {
        // Уже обёрнуто — снимаем маркеры.
        d.text.replace_range(b1 - m..b1, "");
        d.text.replace_range(b0..b0 + m, "");
        byte_to_char(&d.text, b0)..byte_to_char(&d.text, b1 - 2 * m)
    } else {
        // Оборачиваем: сначала правый маркер (иначе сдвинется левый край).
        d.text.insert_str(b1, marker);
        d.text.insert_str(b0, marker);
        byte_to_char(&d.text, b0 + m)..byte_to_char(&d.text, b1 + m)
    };
    d.cursor_fix = Some(new);
}

/// Ставит/снимает заголовок на строке с курсором. Действует на всю строку,
/// выделение при этом тоже становится строкой.
fn set_heading(d: &mut Document, level: u8) {
    let at = char_to_byte(&d.text, d.sel.start);
    let lb = line_bounds(&d.text, at);
    let line = &d.text[lb.clone()];

    // Сколько решёток уже стоит и есть ли пробел после них (это заголовок).
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    let is_head = hashes > 0 && hashes <= 6 && line.as_bytes().get(hashes) == Some(&b' ');
    let body_at = if is_head { hashes + 1 } else { 0 };
    let body = &line[body_at..];

    // Тот же уровень — снимаем заголовок; другой — заменяем префикс.
    let prefix: String = if is_head && hashes.min(3) == level as usize {
        String::new()
    } else {
        format!("{} ", "#".repeat(level as usize))
    };
    let new_line = format!("{prefix}{body}");

    d.text.replace_range(lb.clone(), &new_line);
    let s0 = byte_to_char(&d.text, lb.start);
    let s1 = s0 + new_line.chars().count();
    d.cursor_fix = Some(s0..s1);
}

// ──────────────────────────────── файлы ───────────────────────────────────

fn doc_open(d: &mut Document) {
    let path = d.file_path.trim().to_string();
    if path.is_empty() {
        d.status = String::from("Ошибка: укажите путь к файлу (.docx, .md или .txt).");
        return;
    }
    match doc::read_document(&path) {
        Ok(text) => {
            let lines = text.split('\n').count();
            d.text = text;
            d.cursor_fix = Some(0..0);
            d.status = format!("Открыто: {path} — {lines} строк.");
        }
        Err(e) => d.status = format!("Ошибка: {e}"),
    }
}

fn doc_save(d: &mut Document) {
    let path = d.file_path.trim().to_string();
    if path.is_empty() {
        d.status = String::from("Ошибка: укажите путь для сохранения (например: док.docx).");
        return;
    }
    match doc::write_document(&path, &d.text) {
        // Формат выбирается по расширению — сказать, что именно получилось,
        // важнее, чем молча записать не тот формат.
        Ok(()) => {
            let ext = Path::new(&path)
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            d.status = format!("Сохранено ({ext}): {path}");
        }
        Err(e) => d.status = format!("Ошибка: {e}"),
    }
}

fn doc_new(d: &mut Document) {
    d.text.clear();
    d.cursor_fix = Some(0..0);
    d.status = String::from("Новый документ. Путь к файлу сохранён — можно сохраниться заново.");
}
