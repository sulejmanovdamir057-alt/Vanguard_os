//! Окно «Таблица» — «Кофис», этап 1: замена Excel на Rust.
//!
//! Дочерний модуль `app` по той же причине, что `fs_explorer`: окно висит на
//! `impl VanguardOSApp` и трогает приватные поля `self.sheets` и
//! `self.windows` (private-видимость — предок и его потомки), а помощники —
//! свободные функции с `&mut Sheets`, потому что окно вызывает их внутри
//! `VanguardWindow::show`, где `&mut self` занят рисованием самого окна.
//!
//! Состав:
//! - [`Sheets`] — состояние окна: лист ([`Sheet`] из `core::formula`),
//!   выделение, строка формулы, путь к файлу, статус;
//! - [`sheets_ui`] — панель файлов, строка формулы, сетка и статус;
//! - [`sheets_keys`] — стрелки/печать по сетке, пока ни у кого нет фокуса;
//! - файловые операции: свой CSV-парсер (RFC4180, cp1251/BOM — see
//!   [`decode_bytes`]) и настоящие XLSX через calamine/rust_xlsxwriter.
//!
//! # Решения, которые стоит знать до правок
//!
//! - **Клавиши сетки рисуются ДО строки формулы** и гейтятся на
//!   `!ctx.wants_keyboard_input()` плюс курсор над окном: иначе Enter в
//!   строке формулы (egui сам снимает фокус при Enter) обработался бы и там,
//!   и здесь. `draw_sheets_window` в `update()` вызывается **после**
//!   терминала — его `focus_input_pending` иначе применился бы уже после
//!   нашей проверки клавиш.
//! - **Фокус строки формулы снимается вручную** при клике на ячейку
//!   (`memory.stop_text_input()`): клик по некликабельному виджету фокус egui
//!   не снимает — memory чистит только Escape/Tab/мёртвый виджет, — и стрелки
//!   продолжили бы править текст строки формулы.
//! - **Фокус и курсор запрашиваются ПОСЛЕ show() строки формулы**: запросить
//!   раньше — TextEdit в том же кадре въел бы символ, который мы только что
//!   сами записали в бар (двойная вставка). Курсор в конец — паттерн
//!   `walk_history` из `app.rs`.
//! - **Файлы читаются синхронно, из оболочки** (не через ядро, как «Файлы»):
//!   kрейты calamine/rust_xlsxwriter живут в этом процессе, гонять байты по
//!   IPC ради чтения — только лишний круг, а лимит [`MAX_BYTES`] (8 МиБ)
//!   ограничивает худший случай. Читается только по клику, не каждый кадр.
//! - **Ячейка хранит одну строку и классифицируется заново** ([`classify`]):
//!   текстовая ячейка из XLSX, похожая на число (`"42"`), станет числом, а
//!   дата станет текстом. Это честное упрощение модели, а не баг загрузчика.
//! - **Формулы XLSX кладутся в абсолютные координаты** по `start()` каждого
//!   диапазона отдельно: диапазон значений и диапазон формул разного размера
//!   (формула есть не у каждой ячейки), сравнивать их старты не нужно и
//!   нельзя — смещение начал каждого диапазона уже учтено в его `cells()`.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use eframe::egui;
use calamine::{open_workbook, Data, Reader, Xlsx};

use super::*;
use vanguard_os_lib::core::formula::{self, CellInput, Sheet, Value};

// ─────────────────────────── геометрия и лимиты ───────────────────────────

/// Высота строки данных.
const ROW_H: f32 = 22.0;
/// Высота шапки с буквами столбцов.
const HDR_H: f32 = 24.0;
/// Ширина колонки номеров строк («1», «2», …).
const HDR_W: f32 = 46.0;
/// Ширина столбца данных.
const COL_W: f32 = 64.0;
/// Сколько столбцов показывает окно по умолчанию: A..L = 46 + 12·64 = 814 px
/// влезает в окно 880 без горизонтального скролла (он появится сам, если
/// файл загрузит больше данных или окно сожмут).
const MIN_COLS: usize = 12;
/// Потолок сетки и для загрузки файлов: BL = 64 столбца.
const MAX_COLS: usize = 64;
/// Потолок строк: дальше `body.rows` виртуализирован, но файл шире не грузим —
/// иначе один чужой лист на 100k строк превратил бы каждую правку в перебор.
const MAX_ROWS: usize = 5000;
/// Лимит открываемого файла: дальше — отдельная задача чтения в фоне.
const MAX_BYTES: u64 = 8 * 1024 * 1024;

// Цвета — тёмная тема приложения (стол и окна уже тёмные).
const GRID: egui::Color32 = egui::Color32::from_gray(64);
const HEAD_BG: egui::Color32 = egui::Color32::from_gray(44);
const HEAD_FG: egui::Color32 = egui::Color32::from_gray(170);
// Прозрачность: `from_rgba_unmultiplied` не const — кладём уже премультиплицированное
// (0·36/255, 255·36/255, 66·36/255, 36) = (0, 36, 9, 36): зелёная пелена поверх фона.
const SEL_BG: egui::Color32 = egui::Color32::from_rgba_premultiplied(0, 36, 9, 36);
const SEL_LINE: egui::Color32 = egui::Color32::from_rgb(0, 255, 66);
const NUM_FG: egui::Color32 = egui::Color32::from_gray(230);
const TXT_FG: egui::Color32 = egui::Color32::from_gray(195);
const ERR_FG: egui::Color32 = egui::Color32::from_rgb(255, 96, 96);

// ─────────────────────────────── состояние ────────────────────────────────

/// Состояние окна «Таблица»: сам лист плюс то, что живёт только на экране.
pub struct Sheets {
    /// Данные и формулы. Ключ — `(строка, столбец)`, оба с нуля; движок
    /// ленивый и пересчитывается сам при любой правке.
    sheet: Sheet,
    /// Выбранная ячейка `(row, col)`.
    sel: (usize, usize),
    /// Редактируемый текст выбранной ячейки (сырой, с `=` у формул).
    bar: String,
    /// Бар подменён извне (смена выделения/отмена) — поставить курсор в конец.
    bar_sync: bool,
    /// Печать с клавиатуры начала правку — дать фокус строке формулы со
    /// следующего шага show() (см. док-строку модуля про двойную вставку).
    bar_focus_pending: bool,
    /// Путь к файлу. Нативных диалогов в приложении нет — путь печатают руками.
    file_path: String,
    /// Строка состояния внизу окна (последний текст операции с файлом).
    status: String,
    /// Куда прокрутить сетку при следующем кадре (`scroll_to_row` её гасит).
    scroll_row: Option<usize>,
    /// Сколько столбцов рисовать: MIN_COLS..MAX_COLS, растёт при загрузке
    /// файла, в который данные легли правее.
    cols: usize,
}

impl Sheets {
    pub fn new() -> Self {
        Self {
            sheet: Sheet::new(),
            sel: (0, 0),
            bar: String::new(),
            bar_sync: false,
            bar_focus_pending: false,
            file_path: String::new(),
            status: String::from(
                "Готово. Значение или формула («=SUM(A1:A2)»), путь к файлу — сверху.",
            ),
            scroll_row: None,
            cols: MIN_COLS,
        }
    }
}

impl Default for Sheets {
    fn default() -> Self {
        Self::new()
    }
}

impl VanguardOSApp {
    /// Окно «Таблица». Вызывается в `update()` **после** `draw_terminal_window`:
    /// терминал в том же кадре может запросить фокус в строке ввода, и если
    /// проверка клавиш сетки отработала раньше, оба обработчика увидали бы
    /// разное состояние фокуса (подробнее — в шапке модуля).
    pub(super) fn draw_sheets_window(&mut self, ctx: &egui::Context) {
        self.windows.sheets.show(ctx, |ui| {
            // Захват только `self.sheets`: `self.windows.sheets` уже занят
            // вызовом show — тот же приём, что у draw_fs_window.
            sheets_ui(ui, ctx, &mut self.sheets);
        });
    }
}

// ─────────────────────────────── выделение ────────────────────────────────

/// Фиксирует строку формулы в ячейке. Нет — только если текст реально
/// изменился: [`Sheet::set`] сбрасывает весь кэш пересчёта, а пустая правка
/// не должна гонять пересчёт всей сетки.
fn commit_bar(s: &mut Sheets) {
    if s.sheet.raw(s.sel.0, s.sel.1) != s.bar {
        s.sheet.set(s.sel.0, s.sel.1, s.bar.clone());
    }
}

/// Выделяет ячейку: старая правка фиксируется, бар перечитывается, сетка
/// доскролливается до строки (уже видимая не дёрнется — ScrollArea сам
/// оставит её на месте).
fn select_cell(s: &mut Sheets, row: usize, col: usize) {
    commit_bar(s);
    s.sel = (row.min(MAX_ROWS - 1), col.min(s.cols - 1));
    s.bar = s.sheet.raw(s.sel.0, s.sel.1).to_string();
    s.bar_sync = true;
    s.scroll_row = Some(s.sel.0);
}

// ─────────────────────────────── клавиши ──────────────────────────────────

/// Клавиши сетки: стрелки двигают выделение, печатаемый символ начинает правку
/// в строке формулы.
///
/// Два гейта обязательны:
/// - `!ctx.wants_keyboard_input()` — пока фокус у строки формулы (или
///   терминала), события их: стрелки там двигают курсор текста;
/// - курсор над окном — у egui нет понятия «активное окно», без этого гейта
///   стрелки ехали бы по сетке фонового окна, пока пользователь работает в
///   терминале.
///
/// Enter здесь **не** обрабатывается: его ещё в начале `update()` перехватывает
/// горячая клавиша стола (фокус терминала), а в строке формулы он коммитит сам
/// TextEdit — см. [`sheets_ui`].
fn sheets_keys(ctx: &egui::Context, s: &mut Sheets, win_rect: egui::Rect) {
    if ctx.wants_keyboard_input() {
        return;
    }
    let over = ctx
        .input(|i| i.pointer.hover_pos())
        .is_some_and(|p| win_rect.contains(p));
    if !over {
        return;
    }

    let (row0, col0) = s.sel;
    let cols = s.cols;
    let mut target: Option<(usize, usize)> = None;
    let mut typed = String::new();
    ctx.input(|i| {
        for ev in &i.events {
            match ev {
                egui::Event::Key {
                    key,
                    pressed: true,
                    ..
                } => match key {
                    egui::Key::ArrowUp => target = Some((row0.saturating_sub(1), col0)),
                    egui::Key::ArrowDown => target = Some(((row0 + 1).min(MAX_ROWS - 1), col0)),
                    egui::Key::ArrowLeft => target = Some((row0, col0.saturating_sub(1))),
                    egui::Key::ArrowRight => target = Some((row0, (col0 + 1).min(cols - 1))),
                    _ => {}
                },
                egui::Event::Text(t) => typed.push_str(t),
                _ => {}
            }
        }
    });

    if let Some((r, c)) = target {
        select_cell(s, r, c);
    }
    if !typed.is_empty() {
        // Печать заменяет содержимое, как в Excel: старый бар не коммитим —
        // он и так синхронен с ячейкой (коммит есть на любом смене выделения),
        // а перезапись без коммита — это и есть «ввод нового значения».
        s.bar = typed;
        s.bar_sync = true;
        s.bar_focus_pending = true;
    }
}

// ─────────────────────────────── отрисовка ────────────────────────────────

/// Тело окна: панель файлов → строка формулы → сетка → статус.
///
/// Порядок важен: клавиши сетки гейтятся **до** строки формулы, иначе Enter,
/// снятый TextEdit'ом в этом же кадре, увидел бы уже обработанным состояние.
fn sheets_ui(ui: &mut egui::Ui, ctx: &egui::Context, s: &mut Sheets) {
    // Прямоугольник окна до отрисовки — им гейтятся клавиши сетки.
    let win_rect = ui.max_rect();
    sheets_keys(ctx, s, win_rect);

    // ── Панель файлов: путь печатают руками, нативных диалогов нет ──
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut s.file_path)
                .hint_text("путь: книга.xlsx / данные.csv")
                .desired_width(300.0),
        );
        if ui.button("Открыть").clicked() {
            commit_bar(s);
            sheets_open(s);
        }
        if ui.button("Сохранить").clicked() {
            commit_bar(s);
            sheets_save(s);
        }
        if ui.button("Новый").clicked() {
            sheets_new(s);
        }
    });

    // ── Строка формулы ──
    ui.horizontal(|ui| {
        let name = formula::cell_name(s.sel.1, s.sel.0);
        ui.label(
            egui::RichText::new(name)
                .monospace()
                .strong()
                .color(SEL_LINE)
                .size(13.0),
        );
        // Ровно `id`, а не `id_source`: load_state/store ниже ищут состояние по
        // тому же id, а хэш от содержимого (id_source) менялся бы каждый кадр.
        let resp = ui.add(
            egui::TextEdit::singleline(&mut s.bar)
                .id(egui::Id::new("sheets_bar"))
                .hint_text("значение или =формула")
                .desired_width(ui.available_width().max(120.0)),
        );
        // Enter в однострочном TextEdit сам снимает фокус (egui builder.rs),
        // поэтому здесь достаточно зафиксировать lost_focus.
        if resp.lost_focus() {
            let enter = ctx.input(|i| i.key_pressed(egui::Key::Enter));
            let tab = ctx.input(|i| i.key_pressed(egui::Key::Tab));
            let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            if enter {
                // Как в Excel: коммит и выделение уходит вниз.
                select_cell(s, s.sel.0 + 1, s.sel.1);
            } else if tab {
                // Tab тоже коммитит — и движет вправо, как в Excel.
                select_cell(s, s.sel.0, s.sel.1 + 1);
            } else if esc {
                // Отмена: бар возвращается к ячейке, ничего не записано.
                s.bar = s.sheet.raw(s.sel.0, s.sel.1).to_string();
                s.bar_sync = true;
            }
        }
    });

    // После show(): курсор в конец (паттерн walk_history) и отложенный фокус.
    // Запросить фокус раньше нельзя — см. шапку модуля.
    if s.bar_sync {
        let n = s.bar.chars().count();
        if let Some(mut state) = egui::TextEdit::load_state(ctx, egui::Id::new("sheets_bar")) {
            let end = egui::text::CCursor::new(n);
            state.cursor = egui::text::CCursorRange::one(end).into();
            state.store(ctx, egui::Id::new("sheets_bar"));
        }
        s.bar_sync = false;
    }
    if s.bar_focus_pending {
        ctx.memory_mut(|m| m.request_focus(egui::Id::new("sheets_bar")));
        s.bar_focus_pending = false;
    }

    // ── Сетка ──
    // Строку состояния забираем заранее: `s` уедет внутрь замыкания ниже.
    let status = s.status.clone();
    let (sel_row, sel_col) = s.sel;
    let cols = s.cols;
    let scroll_row = s.scroll_row.take();
    let total_w = HDR_W + cols as f32 * COL_W;

    egui::ScrollArea::horizontal()
        .id_source("sheets_hscroll")
        .show(ui, |ui| {
            // Ячейки вплотную: нулевой отступ даёт геометрию честной сетки —
            // иначе item_spacing залезал бы и между столбцами, и между строками.
            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
            ui.set_min_width(total_w);
            // Высота считается здесь, а не снаружи: горизонтальный скроллбар
            // уже забрал своё место, и таблица встаёт ровно в остаток окна.
            let table_h = ui.available_size_before_wrap().y.clamp(160.0, 900.0);

            let mut builder = egui_extras::TableBuilder::new(ui)
                .striped(false)
                // Клик читаем с Response'а каждой ячейки (см. body ниже).
                // Рядовой подсветки от click'а egui не боимся: свою заливку
                // выделения мы рисуем ПОСЛЕ ряда, она её перекрывает.
                .sense(egui::Sense::click())
                .column(egui_extras::Column::exact(HDR_W))
                .columns(egui_extras::Column::exact(COL_W), cols)
                .min_scrolled_height(table_h)
                .max_scroll_height(table_h);
            // scroll_to_row только по явному запросу: иначе ScrollArea каждый
            // кадр тянула бы к выделению, и руками по сетке было бы не скроллить.
            if let Some(target) = scroll_row {
                builder = builder.scroll_to_row(target, None);
            }

            builder
                .header(HDR_H, |mut header| {
                    header.col(|ui| corner_head(ui));
                    for c in 0..cols {
                        header.col(|ui| col_head(ui, c, sel_col));
                    }
                })
                .body(|body| {
                    // 5000 строк виртуализированы: egui_extras рисует только
                    // попавшие в видимую область.
                    body.rows(ROW_H, MAX_ROWS, |mut row| {
                        let r = row.index();
                        row.col(|ui| row_head(ui, r, sel_row));
                        for c in 0..cols {
                            // Response ячейки штатный (его делает сама таблица
                            // со своим interact) — свой внутри мы не создаём.
                            let (_, resp) = row.col(|ui| cell_paint(ui, s, r, c));
                            if resp.clicked() {
                                // Фокус строки формулы снимаем явно: клик по
                                // некликабельному виджету фокус egui не снимает,
                                // и стрелки остались бы в тексте бара.
                                ctx.memory_mut(|m| m.stop_text_input());
                                select_cell(s, r, c);
                            }
                        }
                    });
                });
        });

    // ── Статус ──
    let err = status.starts_with("Ошибка");
    ui.label(
        egui::RichText::new(status)
            .size(12.0)
            .color(if err { ERR_FG } else { HEAD_FG }),
    );
}

/// Угол шапки над колонкой номеров строк.
fn corner_head(ui: &mut egui::Ui) {
    let rect = ui.max_rect();
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    painter.rect_filled(rect, egui::Rounding::ZERO, HEAD_BG);
    painter.rect_stroke(rect, egui::Rounding::ZERO, egui::Stroke::new(1.0_f32, GRID));
    // «№» в Segoe UI, а не в монопространственном: в Hack ему места нет.
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "№",
        egui::FontId::proportional(12.0),
        HEAD_FG,
    );
}

/// Ячейка шапки: буква столбца, выделенный столбец — зелёная подложка.
fn col_head(ui: &mut egui::Ui, c: usize, sel_col: usize) {
    let rect = ui.max_rect();
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    painter.rect_filled(
        rect,
        egui::Rounding::ZERO,
        if c == sel_col { SEL_BG } else { HEAD_BG },
    );
    painter.rect_stroke(rect, egui::Rounding::ZERO, egui::Stroke::new(1.0_f32, GRID));
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        formula::col_name(c),
        egui::FontId::monospace(12.5),
        if c == sel_col { NUM_FG } else { HEAD_FG },
    );
}

/// Колонка номеров строк: номера справа (как в Excel), выделенный ряд —
/// зелёная подложка. Клик по номеру строку не выделяет — это не модель Excel,
/// а экономия места; выделение всегда по ячейке.
fn row_head(ui: &mut egui::Ui, r: usize, sel_row: usize) {
    let rect = ui.max_rect();
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    painter.rect_filled(
        rect,
        egui::Rounding::ZERO,
        if r == sel_row { SEL_BG } else { HEAD_BG },
    );
    painter.rect_stroke(rect, egui::Rounding::ZERO, egui::Stroke::new(1.0_f32, GRID));
    painter.text(
        egui::pos2(rect.right() - 6.0, rect.center().y),
        egui::Align2::RIGHT_CENTER,
        (r + 1).to_string(),
        egui::FontId::monospace(12.0),
        if r == sel_row { NUM_FG } else { HEAD_FG },
    );
}

/// Одна ячейка данных: зелёный фон выделения поверх рядовой подсветки
/// egui_extras, сетка и текст по типу значения (числа вправо, ошибки красные).
///
/// Клик здесь **не** ловится: `row.col()` возвращает Response на всю ячейку
/// (сам таблица и делает `interact` со своим sense) — свой interact внутри
/// конкурировал бы с ним и порядок регистрации решал бы, чей hover/click
/// победит. Выделение по клику обрабатывается там, где берётся Response.
fn cell_paint(ui: &mut egui::Ui, s: &mut Sheets, r: usize, c: usize) {
    let rect = ui.max_rect();
    let selected = s.sel == (r, c);
    // clip_rect ограничен видимым окном сетки: with_clip_rect заменяет, а не
    // склеивает, поэтому сечение делаем сами — иначе текст из частично
    // видимой крайней строки вылез бы за границы таблицы.
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    if selected {
        painter.rect_filled(rect, egui::Rounding::ZERO, SEL_BG);
    }
    painter.rect_stroke(rect, egui::Rounding::ZERO, egui::Stroke::new(1.0_f32, GRID));
    if selected {
        painter.rect_stroke(rect, egui::Rounding::ZERO, egui::Stroke::new(1.5_f32, SEL_LINE));
    }

    let v = s.sheet.value(r, c);
    let (text, color, right) = match &v {
        Value::Num(_) => (v.display(), NUM_FG, true),
        Value::Bool(_) => (v.display(), NUM_FG, true),
        Value::Err(_) => (v.display(), ERR_FG, true),
        Value::Text(t) if t.is_empty() => (String::new(), TXT_FG, false),
        Value::Text(_) => (v.display(), TXT_FG, false),
    };
    if text.is_empty() {
        return;
    }
    // Длинный текст обрезается клипом ячейки (как в Excel: в соседнюю
    // ячейку он не перетекает — там свой фон).
    let font = egui::FontId::monospace(13.0);
    if right {
        painter.text(
            egui::pos2(rect.right() - 4.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            text,
            font,
            color,
        );
    } else {
        painter.text(
            egui::pos2(rect.left() + 4.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            text,
            font,
            color,
        );
    }
}

// ──────────────────────────────── файлы ───────────────────────────────────

/// Что уже прочитано из файла и готово к переносу в окно.
struct Loaded {
    sheet: Sheet,
    /// Столбцов под данные: сколько легли, но не меньше [`MIN_COLS`].
    cols: usize,
    /// Приписка в статус (например, сколько формул нашли).
    note: String,
}

fn ext_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn sheets_open(s: &mut Sheets) {
    let path = s.file_path.trim().to_string();
    if path.is_empty() {
        s.status = String::from("Ошибка: укажите путь к файлу (.xlsx или .csv).");
        return;
    }
    let ext = ext_of(&path);
    let res = match ext.as_str() {
        "xlsx" | "xlsm" => read_xlsx(&path),
        "csv" | "txt" => read_csv(&path),
        _ => Err(format!("«.{ext}» не поддерживается — нужны .xlsx или .csv.")),
    };
    match res {
        Ok(l) => {
            let n = l.sheet.cells().len();
            s.sheet = l.sheet;
            s.cols = l.cols;
            s.sel = (0, 0);
            s.bar = s.sheet.raw(0, 0).to_string();
            s.bar_sync = true;
            s.scroll_row = Some(0);
            s.status = format!("Открыто: {path} — {n} ячеек{}", l.note);
        }
        Err(e) => s.status = format!("Ошибка: {e}"),
    }
}

fn sheets_save(s: &mut Sheets) {
    let path = s.file_path.trim().to_string();
    if path.is_empty() {
        s.status = String::from("Ошибка: укажите путь для сохранения (например: таблица.xlsx).");
        return;
    }
    let res = match ext_of(&path).as_str() {
        "csv" => save_csv(s, &path),
        "xlsx" | "xlsm" => save_xlsx(s, &path),
        _ => Err(String::from(
            "расширение должно быть .csv или .xlsx — по нему выбирается формат записи.",
        )),
    };
    match res {
        Ok(msg) => s.status = msg,
        Err(e) => s.status = format!("Ошибка: {e}"),
    }
}

fn sheets_new(s: &mut Sheets) {
    s.sheet = Sheet::new();
    s.cols = MIN_COLS;
    s.sel = (0, 0);
    s.bar.clear();
    s.bar_sync = true;
    s.scroll_row = Some(0);
    s.status = String::from("Новый лист. Путь к файлу сохранён — можно сохраниться заново.");
}

// ─────────────────────────────── чтение ───────────────────────────────────

/// Потолки сетки при загрузке файла: шире/выше — отказываемся честно, с именем
/// виновного столбца/строки.
fn guard_cell(ar: usize, ac: usize) -> Result<(), String> {
    if ar >= MAX_ROWS || ac >= MAX_COLS {
        return Err(format!(
            "лист больше сетки: нужен столбец {} / строка {} — предел {} / {}.",
            formula::col_name(ac),
            ar + 1,
            MAX_COLS,
            MAX_ROWS
        ));
    }
    Ok(())
}

fn read_xlsx(path: &str) -> Result<Loaded, String> {
    let mut wb: Xlsx<BufReader<File>> =
        open_workbook(path).map_err(|e| format!("XLSX не открылся: {e}"))?;
    let names = wb.sheet_names();
    let first = names
        .first()
        .cloned()
        .ok_or_else(|| String::from("в книге нет листов"))?;
    let range = wb
        .worksheet_range(&first)
        .map_err(|e| format!("лист «{first}» не читается: {e}"))?;
    // Формулы — отдельным проходом; если книга странная, грузим хотя бы
    // значения (ошибка формулы не должна уронить весь файл).
    let formulas = wb.worksheet_formula(&first).ok();

    let mut sheet = Sheet::new();
    let mut max_c = 0usize;

    // `cells()` отдаёт координаты ОТНОСИТЕЛЬНО начала диапазона — абсолют
    // получаем прибавлением start() этого же диапазона.
    if let Some((sr, sc)) = range.start() {
        let (sr, sc) = (sr as usize, sc as usize);
        for (r, c, d) in range.cells() {
            let (ar, ac) = (sr + r, sc + c);
            guard_cell(ar, ac)?;
            let text = data_text(d);
            if !text.is_empty() {
                sheet.set(ar, ac, text);
                max_c = max_c.max(ac);
            }
        }
    }

    // Налога формул поверх значений: каждая формула кладётся по СВОЕМУ start(),
    // поэтому диапазоны разного размера (формула есть не у каждой ячейки)
    // совпадать не обязаны — и они не обязаны совпадать.
    let mut n_form = 0usize;
    if let Some(fr) = formulas {
        if let Some((sr, sc)) = fr.start() {
            let (sr, sc) = (sr as usize, sc as usize);
            for (r, c, f) in fr.cells() {
                if f.is_empty() {
                    continue;
                }
                let (ar, ac) = (sr + r, sc + c);
                guard_cell(ar, ac)?;
                // В XML Excel хранит формулу БЕЗ «=» — а classify() ждёт её.
                let raw = if f.starts_with('=') {
                    f.clone()
                } else {
                    format!("={f}")
                };
                sheet.set(ar, ac, raw);
                n_form += 1;
                max_c = max_c.max(ac);
            }
        }
    }

    Ok(Loaded {
        sheet,
        cols: MIN_COLS.max(max_c + 1).min(MAX_COLS),
        note: if n_form > 0 {
            format!(" · формул: {n_form}")
        } else {
            String::new()
        },
    })
}

/// Значение ячейки calamine → строка, как её записал бы пользователь.
fn data_text(d: &Data) -> String {
    match d {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Float(x) => formula::fmt_num(*x),
        Data::Int(i) => i.to_string(),
        Data::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        // #DIV/0! и даты у calamine уже с Display — отдаём как есть.
        other => other.to_string(),
    }
}

fn read_csv(path: &str) -> Result<Loaded, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("нет файла: {e}"))?;
    if meta.len() > MAX_BYTES {
        return Err(format!(
            "файл больше {} МиБ — читаем только до {} МиБ.",
            MAX_BYTES / (1024 * 1024),
            MAX_BYTES / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("не читается: {e}"))?;
    let text = decode_bytes(&bytes);
    let delim = sniff_delim(&text);
    let rows = parse_csv(&text, delim);

    let n_r = rows.len();
    let n_c = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if n_r > MAX_ROWS || n_c > MAX_COLS {
        return Err(format!(
            "файл {n_r}×{n_c} ячеек — сетка держит {MAX_ROWS}×{MAX_COLS}."
        ));
    }

    let mut sheet = Sheet::new();
    let mut max_c = 0usize;
    for (r, fields) in rows.iter().enumerate() {
        for (c, v) in fields.iter().enumerate() {
            if !v.is_empty() {
                sheet.set(r, c, v.clone());
                max_c = max_c.max(c);
            }
        }
    }
    Ok(Loaded {
        sheet,
        cols: MIN_COLS.max(max_c + 1).min(MAX_COLS),
        note: format!(
            " · разделитель «{}»",
            if delim == '\t' { "\\t".into() } else { delim.to_string() }
        ),
    })
}

/// Байты → текст: BOM решает за нас, без BOM'а пробуем UTF-8, иначе cp1251 —
/// русский Excel по умолчанию сохраняет CSV именно в cp1251. UTF-16 без BOM
/// не угадываем (там мусор виден сразу, и файл пересохраняют).
fn decode_bytes(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE][..]) {
        return encoding_rs::UTF_16LE.decode(rest).0.into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF][..]) {
        return encoding_rs::UTF_16BE.decode(rest).0.into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::WINDOWS_1251.decode(bytes).0.into_owned(),
    }
}

/// Разделитель по первой строке: у кого больше вхождений, тот и главный, при
/// равенстве побеждает «;» — русский Excel пишет CSV с ним (кандидаты
/// перебираются в порядке приоритета, замена только строгая).
fn sniff_delim(text: &str) -> char {
    let head = text.lines().next().unwrap_or("");
    let mut best = ';';
    let mut best_n = head.matches(';').count();
    for (d, n) in [(',', head.matches(',').count()), ('\t', head.matches('\t').count())] {
        if n > best_n {
            best = d;
            best_n = n;
        }
    }
    best
}

/// Парсер RFC4180: кавычки, `""` как вписанная кавычка, CRLF и одиночный LF
/// как конец строки. Хвостовой перевод строки пустой строкой не считаем.
fn parse_csv(text: &str, delim: char) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        if quoted {
            match c {
                '"' if it.peek() == Some(&'"') => {
                    it.next();
                    field.push('"');
                }
                '"' => quoted = false,
                _ => field.push(c),
            }
        } else {
            match c {
                // Кавычка открывает поле только в его начале; внутри слова —
                // литерал (расхождения с RFC на живых файлах меньше, чем
                // сломанных ячеек от случайных кавычек).
                '"' if field.is_empty() => quoted = true,
                c if c == delim => row.push(std::mem::take(&mut field)),
                '\r' => {
                    if it.peek() == Some(&'\n') {
                        it.next();
                    }
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                _ => field.push(c),
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

// ─────────────────────────────── запись ───────────────────────────────────

/// Прямоугольник непустых ячеек — что реально уходит в файл.
fn used_rect(sheet: &Sheet) -> Option<((usize, usize), (usize, usize))> {
    let mut it = sheet.cells().iter().map(|(&(r, c), _)| (r, c));
    let (mut r0, mut c0) = it.next()?;
    let (mut r1, mut c1) = (r0, c0);
    for (r, c) in it {
        r0 = r0.min(r);
        c0 = c0.min(c);
        r1 = r1.max(r);
        c1 = c1.max(c);
    }
    Some(((r0, c0), (r1, c1)))
}

fn csv_quote(v: &str, delim: char) -> String {
    if v.contains(delim) || v.contains('"') || v.contains('\n') || v.contains('\r') {
        format!("\"{}\"", v.replace('"', "\"\""))
    } else {
        v.to_string()
    }
}

fn save_csv(s: &mut Sheets, path: &str) -> Result<String, String> {
    let Some(((r0, c0), (r1, c1))) = used_rect(&s.sheet) else {
        return Err(String::from("сетка пуста — нечего сохранять."));
    };
    // BOM обязателен: без него русский Excel читает UTF-8 как cp1251.
    let mut out = String::from("\u{FEFF}");
    for r in r0..=r1 {
        if r > r0 {
            out.push_str("\r\n");
        }
        for c in c0..=c1 {
            if c > c0 {
                out.push(';');
            }
            // Значения, не тексты формул: CSV формул не хранит — так же
            // поступает «Сохранить как → CSV» и в самом Excel.
            let v = s.sheet.value(r, c).display();
            out.push_str(&csv_quote(&v, ';'));
        }
    }
    out.push_str("\r\n");
    std::fs::write(path, out).map_err(|e| format!("не записался: {e}"))?;
    Ok(format!(
        "Сохранено (CSV, UTF-8): {}×{} ячеек → {path}",
        r1 - r0 + 1,
        c1 - c0 + 1
    ))
}

/// Разделители аргументов: пользователь мог писать «;» (русская локаль
/// Excel), а в файле xlsx формула живёт с «,». Внутри строк точку с запятой
/// не трогаем.
fn excel_formula(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut in_quotes = false;
    for c in body.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                out.push(c);
            }
            ';' if !in_quotes => out.push(','),
            _ => out.push(c),
        }
    }
    out
}

fn save_xlsx(s: &mut Sheets, path: &str) -> Result<String, String> {
    let n = s.sheet.cells().len();
    if n == 0 {
        return Err(String::from("сетка пуста — нечего сохранять."));
    }
    let mut wb = rust_xlsxwriter::Workbook::new();
    let ws = wb.add_worksheet();
    for (&(r, c), raw) in s.sheet.cells() {
        match formula::classify(raw) {
            // Формулу пишем формулой: пересчитает уже Excel/LibreOffice.
            // `Formula::new` — String в write_formula не заходит сама.
            // RowNum = u32, ColNum = u16 — типы разные, не перепутать.
            CellInput::Formula(body) => {
                let _ = ws.write_formula(
                    r as u32,
                    c as u16,
                    rust_xlsxwriter::Formula::new(format!("={}", excel_formula(&body))),
                );
            }
            CellInput::Number(x) => {
                let _ = ws.write_number(r as u32, c as u16, x);
            }
            CellInput::Text(t) => {
                let _ = ws.write_string(r as u32, c as u16, t);
            }
            CellInput::Empty => {}
        }
    }
    // Ошибки записи отдельных ячеек не собираем: они бывают только за
    // пределами u32 (см. сетку выше), а честный вердикт даёт save().
    wb.save(path).map_err(|e| format!("XLSX не записался: {e}"))?;
    Ok(format!("Сохранено (XLSX): {n} ячеек → {path}"))
}
