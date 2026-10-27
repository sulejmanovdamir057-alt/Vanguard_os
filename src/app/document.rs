//! Окно «Документ» — «Кофис», этап 2: замена Word на Rust.
//!
//! Дочерний модуль `app` по той же причине, что `sheets` и `fs_explorer`:
//! окно висит на `impl VanguardOSApp` и трогает приватные поля `self.document`
//! и `self.windows`, а помощники — свободные функции с `&mut Document`,
//! потому что окно вызывает их внутри `VanguardWindow::show`, где `&mut self`
//! занято рисованием самого окна.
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
//!
//! # Поиск, замена, масштаб и отмена
//!
//! - **layouter вызывается каждый кадр** (`builder.rs:503` зовёт его без
//!   кэша по своему состоянию), поэтому подсветка найденного обновляется сама
//!   — никакой инвалидации галеи не требуется. Кэшируется только сама раскладка
//!   `LayoutJob`, и её ключ меняется вместе с секциями.
//! - **Подсветка режет секции, а не накладывается поверх.** Совпадение может
//!   пересечь границу маркера (`**жирное**`), поэтому [`paint_hits`] сначала
//!   режет куски по границам совпадений и лишь потом красит их — инвариант
//!   «каждый байт ровно один раз» при этом сохраняется, меняется только формат.
//!   Границы режутся по байтам, и это безопасно: и совпадения (подстрока целиком),
//!   и секции разметки всегда начинаются и кончаются на границе символа.
//! - **Все правки текста идут через [`touch`]** — версия текста. По ней поиск
//!   понимает, что совпадения устарели; вариант, посчитанный «на глазок» по
//!   длине текста, промахнётся на правке, не меняющей длину.
//! - **`Undoer` отдаётся клоном.** `TextEditState::undoer()` возвращает копию
//!   стека (поле — `Arc<Mutex<..>>`), поэтому кнопка «Отменить» делает pop по
//!   копии и **записывает стек назад** через `set_undoer` — без этого стек
//!   не сдвигается, а текст откатывается.
//! - **Масштаб — кегль в раскладке, а не зум окна.** Умножаем `FontId::size`
//!   на `zoom`; высота области прокрутки умножается на то же число, иначе при
//!   50% в окно лезло бы вдвое больше строк.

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
/// Сколько строк текста видно без прокрутки (при масштабе 100%).
const VISIBLE_ROWS: usize = 22;

/// Цвета — тёмная тема приложения.
const TXT_FG: egui::Color32 = egui::Color32::from_gray(215);
/// Маркеры (`**`, `*`, `#`) и префиксы заголовков: видно, но не мешает читать.
const MARK_FG: egui::Color32 = egui::Color32::from_gray(105);
const ERR_FG: egui::Color32 = egui::Color32::from_rgb(255, 96, 96);

/// Фон под найденным. Тёплый по тёмной теме, но приглушённый — жёлтым
/// заливать весь абзац неприлично.
const HIT_FG: egui::Color32 = egui::Color32::from_rgb(66, 58, 28);
/// Фон под текущим совпадением — на ступень ярче, чтобы глаз цеплялся.
const HIT_CUR_FG: egui::Color32 = egui::Color32::from_rgb(126, 100, 34);

/// Масштаб: от половины до тройного, шаг 10%.
const ZOOM_MIN: f32 = 0.5;
const ZOOM_MAX: f32 = 3.0;
const ZOOM_STEP: f32 = 0.1;

/// Потолок подсвеченных совпадений. Дальше подсветка не нужна, а кусков
/// в раскладке становится неприлично много.
const MAX_HITS: usize = 500;

/// Идентификатор текстового поля. egui выводит его из `.id(...)` — здесь
/// он задан явно, чтобы панель кнопок могла достать состояние и стек отмены.
fn doc_text_id() -> egui::Id {
    egui::Id::new("doc_text")
}
/// Поле «Найти». Явный id, чтобы хоткеи знали, у какого поля сейчас фокус.
fn find_q_id() -> egui::Id {
    egui::Id::new("doc_find_q")
}
/// Поле «Заменить на».
fn find_r_id() -> egui::Id {
    egui::Id::new("doc_find_r")
}

// ─────────────────────────────── состояние ────────────────────────────────

/// Поиск и замена. Живёт только на экране: к документу отношения не имеет.
#[derive(Default)]
struct FindState {
    open: bool,
    /// Панель замены раскрыта (Ctrl+H открывает сразу с ней).
    replace: bool,
    query: String,
    replacement: String,
    /// Совпадения — **байтовые** диапазоны по `Document::text`, по возрастанию
    /// и без наложений (так отдаёт `match_indices`).
    matches: Vec<Range<usize>>,
    /// Какое совпадение сейчас под курсором — оно подсвечено ярче.
    current: usize,
    /// Попросить прокрутить окно до текущего совпадения (ставит [`find_goto`]).
    scroll: bool,
    /// Поставить фокус в поле запроса / поля замены после отрисовки.
    focus_q: bool,
    focus_r: bool,
    /// По каким данным совпадения посчитаны: запрос и версия текста.
    /// Если оба совпали — пересчёт не нужен.
    built_query: String,
    built_version: u64,
}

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
    /// Поиск/замена.
    find: FindState,
    /// Масштаб текста (1.0 = 100%). Масштабирует кегль в раскладке.
    zoom: f32,
    /// Счётчик правок текста. Двигается [`touch`] и движением самой TextEdit;
    /// по нему поиск понимает, что совпадения устарели.
    text_version: u64,
}

/// Все правки текста идут через неё. Версия двигает пересчёт совпадений поиска.
fn touch(d: &mut Document) {
    d.text_version += 1;
}

impl Document {
    pub fn new() -> Self {
        Self {
            text: String::from(
                "# Документ\n\
                 Это **жирный** текст, а это *курсив*. Строка начинается с `# ` — это заголовок.\n\
                 \n\
                 Нажмите кнопки Ж/К/З1..З3 над текстом, чтобы выделить курсором фрагмент и оформить его.\n\
                 Ctrl+F — поиск, Ctrl+H — замена, Ctrl+Z — отмена, Ctrl+колесо — масштаб.\n\
                 Формат сохраняется в настоящий `.docx` (Файл → Сохранить).",
            ),
            file_path: String::new(),
            status: String::from(
                "Готово. Заголовки — «# » в начале строки, жирный — **текст**, курсив — *текст*.",
            ),
            sel: 0..0,
            cursor_fix: None,
            find: FindState::default(),
            zoom: 1.0,
            text_version: 0,
        }
    }
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

impl VanguardOSApp {
    /// Окно «Документ».
    ///
    /// Своих глобальных клавиш раньше не было; теперь есть — [`document_keys`],
    /// и они гейтятся **по курсору над окном**, а не по `wants_keyboard_input`:
    /// Ctrl+F должен работать именно тогда, когда набирают текст в этом окне.
    pub(super) fn draw_document_window(&mut self, ctx: &egui::Context) {
        self.windows.document.show(ctx, |ui| {
            // Захват только `self.document`: `self.windows.document` уже занят
            // вызовом show — тот же приём, что у draw_sheets_window.
            document_ui(ui, ctx, &mut self.document);
        });
    }
}

// ─────────────────────────────── отрисовка ────────────────────────────────

/// Тело окна: панель файлов → панель форматирования → поиск → текст → статус.
///
/// Панель кнопок рисуется **до** TextEdit и меняет текст сразу, так что
/// отрисовка ниже уже показывает результат клика в том же кадре.
fn document_ui(ui: &mut egui::Ui, ctx: &egui::Context, d: &mut Document) {
    // Прямоугольник окна до отрисовки — им гейтятся клавиши (как в `sheets`).
    let win_rect = ui.max_rect();
    document_keys(ctx, d, win_rect);

    // ── Панель файлов: путь печатают руками, нативных диалогов нет ──
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut d.file_path)
                .hint_text("путь: док.docx / док.md / док.txt")
                .desired_width(240.0),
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

    // ── Панель форматирования + правки + масштаб ──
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
        ui.separator();
        if ui
            .button("Найти")
            .on_hover_text("поиск и замена (Ctrl+F / Ctrl+H)")
            .clicked()
        {
            d.find.open = true;
            d.find.focus_q = true;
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

        // Правый край той же строки. В `right_to_left` первый добавленный
        // виджет оказывается самым правым, поэтому порядок ниже читается
        // справа налево: «Отменить Вернуть | − 100% +».
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("+").on_hover_text("увеличить (Ctrl +)").clicked() {
                d.zoom = (d.zoom + ZOOM_STEP).min(ZOOM_MAX);
            }
            ui.label(
                egui::RichText::new(format!("{}%", (d.zoom * 100.0).round() as i32))
                    .size(12.0)
                    .color(MARK_FG),
            );
            if ui.button("−").on_hover_text("уменьшить (Ctrl -)").clicked() {
                d.zoom = (d.zoom - ZOOM_STEP).max(ZOOM_MIN);
            }
            ui.separator();
            if ui.button("Вернуть").on_hover_text("повтор (Ctrl+Y)").clicked() {
                doc_redo(ctx, d);
            }
            if ui.button("Отменить").on_hover_text("отменить (Ctrl+Z)").clicked() {
                doc_undo(ctx, d);
            }
        });
    });

    // ── Панель поиска и замены ──
    if d.find.open {
        find_bar(ui, d);
    }
    // Совпадения считаем здесь же — панель выше уже могла изменить запрос,
    // а раскладка ниже берёт их готовыми.
    find_sync(d);
    let hits: Vec<Range<usize>> = if d.find.open {
        d.find.matches.clone()
    } else {
        Vec::new()
    };
    let zoom = d.zoom;

    // ── Текст документа ──
    // Высота считается от числа строк, а не от галеи: TextEdit сам не скроллится
    // и рос бы на весь документ (см. шапку модуля). На масштаб умножаем, иначе
    // при 50% в окно лезло бы вдвое больше строк, чем видно «нормально».
    let row_h = ui.text_style_height(&egui::TextStyle::Body) * zoom;
    let cur_hit = d.find.current;
    let mut layouter = |ui: &egui::Ui, text: &str, wrap_width: f32| {
        let mut job = doc_layout_job(text, &hits, cur_hit, zoom);
        job.wrap.max_width = wrap_width;
        ui.fonts(|f| f.layout_job(job))
    };
    egui::ScrollArea::vertical()
        .id_source("doc_vscroll")
        .auto_shrink([false, false])
        .max_height(row_h * VISIBLE_ROWS as f32)
        .show(ui, |ui| {
            let out = egui::TextEdit::multiline(&mut d.text)
                .id(doc_text_id())
                .hint_text("начните печатать…")
                .desired_width(f32::INFINITY)
                .layouter(&mut layouter)
                .show(ui);
            // Выделение запоминаем ПОСЛЕ show(): кнопки выше читают его в
            // следующем кадре, когда egui уже посчитал курсор по новой галее.
            if let Some(cr) = out.cursor_range {
                d.sel = cr.as_sorted_char_range();
            }
            // Печать в самом поле — та же правка текста, что и кнопками.
            if out.response.changed() {
                touch(d);
            }
            // Прокрутка до текущего совпадения: egui помнит цель только один
            // кадр, так что просим её здесь, где известна галея.
            if std::mem::take(&mut d.find.scroll) {
                if let Some(cr) = out.cursor_range {
                    let r = out.galley.pos_from_cursor(&cr.primary);
                    let r = egui::Rect::from_min_size(r.min + out.galley_pos.to_vec2(), r.size());
                    ui.scroll_to_rect(r, Some(egui::Align::Center));
                }
            }
        });

    // ── Курсор после правки панелью кнопок ──
    // Текст уже перерисован выше, теперь возвращаем курсор на новое место.
    if let Some(r) = d.cursor_fix.take() {
        let a = char_to_byte(&d.text, r.start);
        let b = char_to_byte(&d.text, r.end);
        let (ca, cb) = (byte_to_char(&d.text, a), byte_to_char(&d.text, b));
        if let Some(mut state) = egui::TextEdit::load_state(ctx, doc_text_id()) {
            state.cursor = egui::text::CCursorRange::two(
                egui::text::CCursor::new(ca),
                egui::text::CCursor::new(cb),
            )
            .into();
            state.store(ctx, doc_text_id());
        }
    }

    // ── Статус ──
    let err = d.status.starts_with("Ошибка");
    let chars = d.text.chars().count();
    let words = d.text.split_whitespace().count();
    let lines = d.text.split('\n').count();
    // ~200 слов в минуту — обычный темп чтения; минимум минута, чтобы
    // пустой документ не показывал «0 мин».
    let mins = (words / 200).max(1);
    // Позиция курсора: пустое выделение = курсор, так что `sel.start` и есть
    // char-индекс того, где сейчас курсор.
    let ci = d.sel.start.min(chars);
    let bi = char_to_byte(&d.text, ci);
    let line = d.text[..bi].matches('\n').count() + 1;
    let line_start = d.text[..bi].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = ci - d.text[..line_start].chars().count() + 1;

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(&d.status)
                .size(12.0)
                .color(if err { ERR_FG } else { TXT_FG }),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(format!("{words} слов · {chars} симв · {lines} стр · {mins} мин"))
                    .size(12.0)
                    .color(MARK_FG),
            );
            ui.label(
                egui::RichText::new(format!("стр. {line}, кол. {col}"))
                    .size(12.0)
                    .color(MARK_FG),
            );
        });
    });
}

/// Панель поиска и замены. Рисуется над текстом; всё состояние — в [`FindState`].
///
/// Enter в полях здесь **не** обрабатывается: его перехватывает [`document_keys`],
/// пока фокус в поле. Так фокус остаётся на месте и Enter можно жать подряд.
fn find_bar(ui: &mut egui::Ui, d: &mut Document) {
    ui.horizontal(|ui| {
        ui.label("Найти:");
        let resp = ui.add(
            egui::TextEdit::singleline(&mut d.find.query)
                .id(find_q_id())
                .desired_width(200.0)
                .hint_text("текст для поиска"),
        );
        if std::mem::take(&mut d.find.focus_q) {
            resp.request_focus();
        }

        let n = d.find.matches.len();
        if n == 0 {
            if !d.find.query.is_empty() {
                ui.label(egui::RichText::new("нет совпадений").size(12.0).color(ERR_FG));
            }
        } else {
            ui.label(
                egui::RichText::new(format!("{}/{}", d.find.current + 1, n))
                    .size(12.0)
                    .color(MARK_FG),
            );
        }
        if ui.button("◀").on_hover_text("предыдущее (Shift+F3)").clicked() {
            find_goto(d, -1);
        }
        if ui.button("▶").on_hover_text("следующее (F3)").clicked() {
            find_goto(d, 1);
        }
        if ui
            .button(if d.find.replace {
                "Скрыть замену"
            } else {
                "Замена"
            })
            .on_hover_text("Ctrl+H")
            .clicked()
        {
            d.find.replace = !d.find.replace;
            if d.find.replace {
                d.find.focus_r = true;
            }
        }
        if ui.button("✕").on_hover_text("закрыть (Esc)").clicked() {
            d.find.open = false;
        }
    });

    if d.find.replace {
        ui.horizontal(|ui| {
            ui.label("Заменить на:");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut d.find.replacement)
                    .id(find_r_id())
                    .desired_width(200.0),
            );
            if std::mem::take(&mut d.find.focus_r) {
                resp.request_focus();
            }
            if ui.button("Заменить").on_hover_text("текущее совпадение (Enter)").clicked() {
                find_replace_current(d);
            }
            if ui.button("Заменить всё").on_hover_text("все совпадения").clicked() {
                find_replace_all(d);
            }
        });
    }
}

// ──────────────────────────────── хоткеи ──────────────────────────────────

/// Клавиши окна «Документ»: поиск, замена, навигация по совпадениям, масштаб.
///
/// В отличие от [`sheets`] здесь **нет** гейта на `wants_keyboard_input`:
/// Ctrl+F должен срабатывать именно тогда, когда набирают текст в этом окне,
/// то есть когда TextEdit держит фокус. Гейт один — курсор над окном; без
/// него хоткеи ехали бы по документу, пока пользователь работает в терминале.
///
/// `consume_key` убирает событие из очереди **до** отрисовки TextEdit, поэтому
/// ни одно из перечисленных сочетаний не достаётся текстовому полю.
fn document_keys(ctx: &egui::Context, d: &mut Document, win_rect: egui::Rect) {
    let over = ctx
        .input(|i| i.pointer.hover_pos())
        .is_some_and(|p| win_rect.contains(p));
    if !over {
        return;
    }

    let focused = ctx.memory(|m| m.focused());
    let find_q_focused = focused == Some(find_q_id());
    let find_r_focused = focused == Some(find_r_id());

    let mut open_find = false;
    let mut open_replace = false;
    let mut goto_next = false;
    let mut goto_prev = false;
    let mut zoom_in = false;
    let mut zoom_out = false;
    let mut zoom_100 = false;
    let mut close_find = false;
    let mut enter_q = false;
    let mut enter_r = false;

    ctx.input_mut(|i| {
        let cmd = egui::Modifiers::COMMAND;
        open_find = i.consume_key(cmd, egui::Key::F);
        open_replace = i.consume_key(cmd, egui::Key::H);
        // F3 — как в Windows, Ctrl+G — как в браузерах; Shift+F3 — назад.
        goto_next = i.consume_key(egui::Modifiers::NONE, egui::Key::F3)
            || i.consume_key(cmd, egui::Key::G);
        goto_prev = i.consume_key(egui::Modifiers::SHIFT, egui::Key::F3);
        // `Equals` — это клавиша «=+»: без Shift это «=», с Shift — «+».
        zoom_in = i.consume_key(cmd, egui::Key::Equals) || i.consume_key(cmd, egui::Key::Plus);
        zoom_out = i.consume_key(cmd, egui::Key::Minus);
        zoom_100 = i.consume_key(cmd, egui::Key::Num0);
        // Esc отдаём только когда панель открыта — иначе это чужая клавиша.
        close_find = d.find.open && i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
        // Enter в полях поиска = переход/замена. Перехватываем, пока фокус там:
        // в текстовом поле Enter вставляет перенос, и рвать его нельзя.
        enter_q = find_q_focused && i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
        enter_r = find_r_focused && i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
    });

    if open_find {
        d.find.open = true;
        d.find.focus_q = true;
    }
    if open_replace {
        d.find.open = true;
        d.find.replace = true;
        d.find.focus_r = true;
    }
    if close_find {
        d.find.open = false;
    }
    if goto_next && d.find.open {
        find_goto(d, 1);
    }
    if goto_prev && d.find.open {
        find_goto(d, -1);
    }
    if enter_q {
        find_goto(d, 1);
    }
    if enter_r {
        find_replace_current(d);
    }

    if zoom_in {
        d.zoom = (d.zoom + ZOOM_STEP).min(ZOOM_MAX);
    }
    if zoom_out {
        d.zoom = (d.zoom - ZOOM_STEP).max(ZOOM_MIN);
    }
    if zoom_100 {
        d.zoom = 1.0;
    }

    // Ctrl+колесо — масштаб, как в браузере. Перехватываем и гасим прокрутку,
    // иначе вместе с масштабом уехал бы бы и ScrollArea.
    if ctx.input(|i| i.modifiers.ctrl) {
        let dz = ctx.input(|i| i.raw_scroll_delta.y + i.smooth_scroll_delta.y);
        if dz.abs() > 0.0 {
            ctx.input_mut(|i| {
                i.raw_scroll_delta = egui::Vec2::ZERO;
                i.smooth_scroll_delta = egui::Vec2::ZERO;
            });
            let step = if dz > 0.0 { ZOOM_STEP } else { -ZOOM_STEP };
            d.zoom = (d.zoom + step).clamp(ZOOM_MIN, ZOOM_MAX);
        }
    }
}

// ──────────────────────────────── поиск ───────────────────────────────────

/// Пересчитывает совпадения, если запрос или текст изменились с последнего раза.
///
/// Сверяем **и** запрос, **и** версию текста: правка, не меняющая длину
/// (`а` → `б`), легла бы мимо проверки «длина та же» и оставила бы подсветку
/// на старых местах.
fn find_sync(d: &mut Document) {
    if d.find.built_query == d.find.query && d.find.built_version == d.text_version {
        return;
    }
    d.find.built_query = d.find.query.clone();
    d.find.built_version = d.text_version;
    d.find.matches.clear();

    let q = &d.find.query;
    if !q.is_empty() {
        // `match_indices` отдаёт непересекающиеся вхождения по возрастанию —
        // ровно то, что нужно и подсветке, и «заменить всё».
        for (i, _) in d.text.match_indices(q).take(MAX_HITS) {
            d.find.matches.push(i..i + q.len());
        }
    }
    if d.find.current >= d.find.matches.len() {
        d.find.current = d.find.matches.len().saturating_sub(1);
    }
}

/// Переход к следующему (`dir = 1`) или предыдущему (`dir = -1`) совпадению.
///
/// Совпадение выделяется курсором (через `cursor_fix`) и просит прокрутить
/// к нему окно; циклически, как в редакторах.
fn find_goto(d: &mut Document, dir: i64) {
    if d.find.matches.is_empty() {
        return;
    }
    let n = d.find.matches.len() as i64;
    d.find.current = ((d.find.current as i64 + dir).rem_euclid(n)) as usize;

    let r = d.find.matches[d.find.current].clone();
    d.cursor_fix = Some(byte_to_char(&d.text, r.start)..byte_to_char(&d.text, r.end));
    d.find.scroll = true;
}

/// Заменяет текущее совпадение и остаётся на месте — дальше по тексту.
fn find_replace_current(d: &mut Document) {
    if d.find.matches.is_empty() {
        return;
    }
    let r = d.find.matches[d.find.current].clone();
    let rep = d.find.replacement.clone();

    d.text.replace_range(r.clone(), &rep);
    touch(d);
    // Курсор — сразу за вставленным: так «Заменить» Enter'ом можно жать подряд.
    let end = r.start + rep.len();
    d.cursor_fix = Some(byte_to_char(&d.text, end)..byte_to_char(&d.text, end));

    find_sync(d);
    if !d.find.matches.is_empty() {
        d.find.current = d.find.current.min(d.find.matches.len() - 1);
    }
}

/// Заменяет все совпадения разом.
///
/// Собираем новый текст целиком, а не правим по одному: каждая замена сдвигает
/// индексы остальных совпадений, и правка «по одному» поехала бы. Совпадения
/// идут по возрастанию и не пересекаются, так что проход один и без сюрпризов.
fn find_replace_all(d: &mut Document) {
    if d.find.matches.is_empty() {
        return;
    }
    let rep = d.find.replacement.clone();
    let mut out = String::with_capacity(d.text.len());
    let mut last = 0usize;
    for r in &d.find.matches {
        out.push_str(&d.text[last..r.start]);
        out.push_str(&rep);
        last = r.end;
    }
    out.push_str(&d.text[last..]);

    let n = d.find.matches.len();
    d.text = out;
    touch(d);
    d.status = format!("Заменено вхождений: {n}.");
    d.cursor_fix = Some(0..0);
    find_sync(d);
    d.find.current = 0;
}

// ─────────────────────────── отмена и повтор ──────────────────────────────

/// Шаг по стеку отмены TextEdit: `undo = true` — отменить, иначе повторить.
///
/// Стек принадлежит TextEdit, а не [`Document`], — кнопки просто дублируют
/// Ctrl+Z / Ctrl+Y. Единственная тонкость: [`egui::TextEditState::undoer`]
/// возвращает **клон** стека (поле — `Arc<Mutex<..>>`), поэтому pop делается
/// по копии, а сам стек записывается назад через `set_undoer`.
fn doc_stack_step(ctx: &egui::Context, d: &mut Document, undo: bool) {
    let id = doc_text_id();
    let Some(mut state) = egui::TextEdit::load_state(ctx, id) else {
        return;
    };

    // Текущее состояние — то, с чем Undoer сверяет верхушку стека.
    // `ccursor_range()` deprecated в 0.28 — каноничный путь через `cursor`.
    let cur = (
        state
            .cursor
            .char_range()
            .unwrap_or_else(|| egui::text::CCursorRange::one(egui::text::CCursor::new(0))),
        d.text.clone(),
    );

    let mut stack = state.undoer();
    let got = if undo {
        stack.undo(&cur)
    } else {
        stack.redo(&cur)
    }
    .map(|(cr, txt)| (*cr, txt.clone()));

    if let Some((cr, txt)) = got {
        d.text = txt;
        touch(d);
        // CCursor уже в **символьных** индексах — конвертация не нужна.
        let chars = d.text.chars().count();
        let (a, b) = (
            cr.primary.index.min(chars),
            cr.secondary.index.min(chars),
        );
        d.cursor_fix = Some(a.min(b)..a.max(b));
        state.set_undoer(stack);
        state.store(ctx, id);
    }
}

/// Кнопка «Отменить» (и Ctrl+Z у TextEdit) — см. [`doc_stack_step`].
fn doc_undo(ctx: &egui::Context, d: &mut Document) {
    doc_stack_step(ctx, d, true);
}

/// Кнопка «Вернуть» (и Ctrl+Y у TextEdit) — см. [`doc_stack_step`].
fn doc_redo(ctx: &egui::Context, d: &mut Document) {
    doc_stack_step(ctx, d, false);
}

// ─────────────────────────── отрисовка текста ─────────────────────────────

/// Собирает `LayoutJob` для всего документа: заголовки крупнее, маркеры
/// приглушены, жирный — отдельной гарнитурой, найденное — фоном.
///
/// Инвариант: каждый байт `text` попадает в job ровно один раз и по порядку —
/// иначе поедут позиции курсора (см. шапку модуля). Подсветка [`paint_hits`]
/// нарушить его не может: она меняет только формат кусков.
///
/// `zoom` умножает кегли — это и есть масштаб документа. `cur` — индекс
/// текущего совпадения: оно подсвечивается ярче остальных.
fn doc_layout_job(
    text: &str,
    hits: &[Range<usize>],
    cur: usize,
    zoom: f32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    // egui иначе сам переносит строки по \n, и наши секции разъедутся.
    job.break_on_newline = true;

    let body = egui::FontId::proportional(BODY_PT * zoom);
    let plain = egui::TextFormat {
        font_id: body.clone(),
        color: TXT_FG,
        ..Default::default()
    };

    // Секции собираем сначала в список, а не сразу в job: подсветка должна
    // резать их по границам совпадений, а `job.append` уже не редактируется.
    // Значения — байтовые границы в исходном `text` плюс формат.
    let mut pieces: Vec<(Range<usize>, egui::TextFormat)> = Vec::new();
    // Байтовое смещение начала текущей строки внутри `text`.
    let mut base = 0usize;

    for (n, line) in text.split('\n').enumerate() {
        if n > 0 {
            // Перенос строки — тоже секция: без неё галея потеряла бы байт.
            pieces.push((base - 1..base, plain.clone()));
        }
        let line_start = base;

        // ── Заголовок: префикс `# ` показываем приглушённым, тело — крупно ──
        let hashes = line.bytes().take_while(|&b| b == b'#').count();
        let is_head = hashes > 0 && hashes <= 6 && line.as_bytes().get(hashes) == Some(&b' ');
        let (head_font, body_at) = if is_head {
            let lvl = (hashes.min(3) - 1) as usize;
            let font = egui::FontId::new(
                HEAD_PT[lvl] * zoom,
                // `FontFamily::Name("strong")` привязан в app.rs; на непривязанном
                // egui падает, фолбэк — там же.
                egui::FontFamily::Name("strong".into()),
            );
            pieces.push((line_start..line_start + hashes + 1, egui::TextFormat {
                font_id: font.clone(),
                color: MARK_FG,
                ..Default::default()
            }));
            (font, hashes + 1)
        } else {
            (body.clone(), 0)
        };

        // ── Инлайн-разметка: маркеры своим форматом, текст — жирным/курсивом ──
        let rest = &line[body_at..];
        let rest_start = line_start + body_at;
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
                pieces.push((
                    rest_start + seg..rest_start + i,
                    inline_fmt(&head_font, bold, italic),
                ));
            }
            pieces.push((rest_start + i..rest_start + i + mlen, egui::TextFormat {
                font_id: head_font.clone(),
                color: MARK_FG,
                ..Default::default()
            }));
            if mlen == 2 {
                bold = !bold;
            } else {
                italic = !italic;
            }
            i += mlen;
            seg = i;
        }
        if rest.len() > seg {
            pieces.push((
                rest_start + seg..rest_start + rest.len(),
                inline_fmt(&head_font, bold, italic),
            ));
        }

        // +1 — сам `\n`; он станет секцией на следующей итерации.
        base += line.len() + 1;
    }

    paint_hits(&mut pieces, hits, cur);

    for (r, fmt) in pieces {
        // Срез обязан попадать на границу символа — иначе `&text[r]` упадёт.
        // Так и есть: и границы секций, и границы совпадений (подстрока целиком)
        // всегда на границах символов.
        job.append(&text[r], 0.0, fmt);
    }
    job
}

/// Режет секции по границам совпадений и красит их фоном.
///
/// Совпадение может пересечь границу маркера (`**жирный` внутри `**жирный**`),
/// поэтому красить «поверх» нельзя — секции режутся. Инвариант
/// «каждый байт ровно один раз и по порядку» сохраняется: меняется только
/// формат, границы кусков только уточняются.
///
/// `cur` — индекс текущего совпадения: оно палится ярче ([`HIT_CUR_FG`]),
/// иначе глазу не за что зацепиться, когда их двадцать.
fn paint_hits(pieces: &mut Vec<(Range<usize>, egui::TextFormat)>, hits: &[Range<usize>], cur: usize) {
    if hits.is_empty() {
        return;
    }

    // Все границы, по которым режем: начало и конец каждого совпадения.
    let mut cuts: Vec<usize> = Vec::with_capacity(hits.len() * 2);
    for h in hits {
        cuts.push(h.start);
        cuts.push(h.end);
    }
    cuts.sort_unstable();
    cuts.dedup();

    let mut out: Vec<(Range<usize>, egui::TextFormat)> =
        Vec::with_capacity(pieces.len() + cuts.len());
    for (range, fmt) in pieces.drain(..) {
        // Границы внутри этого куска; сами края уже в списке.
        let mut stops: Vec<usize> = vec![range.start];
        stops.extend(cuts.iter().copied().filter(|&c| c > range.start && c < range.end));
        stops.push(range.end);

        for w in stops.windows(2) {
            let sub = w[0]..w[1];
            let mut f = fmt.clone();
            if let Some(idx) = hits.iter().position(|h| sub.start >= h.start && sub.end <= h.end) {
                f.background = if idx == cur { HIT_CUR_FG } else { HIT_FG };
            }
            out.push((sub, f));
        }
    }
    *pieces = out;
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
    touch(d);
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
    touch(d);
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
            touch(d);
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
    touch(d);
    d.cursor_fix = Some(0..0);
    d.status = String::from("Новый документ. Путь к файлу сохранён — можно сохраниться заново.");
}

// ──────────────────────────────── тесты ───────────────────────────────────
//
// Проверяют то, что компилятор не проверит: инвариант галеи (каждый байт
// исходника ровно один раз и по порядку) и логику поиска/замены. Инвариант
// ломается молча — egui просто начнёт считать курсор по чужим смещениям.

#[cfg(test)]
mod tests {
    use super::*;

    /// Тексты, на которых проверяется инвариант: заголовки, инлайн-разметка,
    /// кириллица (2 байта на символ), пустой документ, документ без `\n` в конце.
    const SAMPLES: &[&str] = &[
        "",
        "одна строка",
        "одна строка\n",
        "# Заголовок\nтекст с **жирным** и *курсивом*\n",
        "# З1\n## З2\n### З3\n#### З4\n",
        "**жирный**\n*курсив*\n**смешанный *внутри* маркер**\n",
        "кириллица: ёж, ёлка\nвторая строка\n",
        "###\nбез пробела после решёток — не заголовок\n",
        "\n\n\nподряд пустые строки\n",
        "конец без переноса **жирный хвост**",
    ];

    /// Инвариант: `LayoutJob` воспроизводит исходный текст байт-в-байт.
    ///
    /// Это единственная защита от самой дорогой поломки окна: если layouter
    /// съест байт, egui посчитает позиции курсора по чужим смещениям и весь
    /// редактор поедет — а компилятор это не увидит.
    fn assert_galley_invariant(text: &str, hits: &[Range<usize>], zoom: f32) {
        let job = doc_layout_job(text, hits, 0, zoom);
        assert_eq!(
            job.text, text,
            "layouter исказил текст (zoom={zoom}, hits={hits:?})"
        );
    }

    #[test]
    fn layout_job_keeps_every_byte() {
        for text in SAMPLES {
            for zoom in [0.5, 1.0, 2.5] {
                assert_galley_invariant(text, &[], zoom);
            }
        }
    }

    /// Подсветка режет секции, но не должна терять или дублировать байты —
    /// даже когда совпадение пересекает границу маркера.
    #[test]
    fn paint_hits_keeps_every_byte() {
        for text in SAMPLES {
            let hits: Vec<Range<usize>> = text
                .char_indices()
                .filter(|(i, _)| *i % 3 == 0)
                .map(|(i, c)| i..(i + c.len_utf8()))
                .collect();
            for zoom in [1.0, 2.0] {
                let job = doc_layout_job(text, &hits, 0, zoom);
                assert_eq!(
                    job.text, *text,
                    "подсветка исказила текст (zoom={zoom})"
                );
            }
        }
    }

    /// Совпадение ровно на границе маркера `**` — самый неприятный случай:
    /// кусок обязан разрезаться, а оба фрагмента покраситься.
    #[test]
    fn paint_hits_splits_at_marker_boundary() {
        //             0123456789
        let text = "a **b** c";
        // Совпадение `*b*` — заходит на оба маркера и на текст между ними.
        let hits = vec![2..6];
        let mut pieces: Vec<(Range<usize>, egui::TextFormat)> = Vec::new();
        // Три секции как их собрал бы layouter: `a `, `**`, `b`, `**`, ` c`.
        for (a, b) in [(0, 2), (2, 4), (4, 5), (5, 7), (7, 9)] {
            pieces.push((a..b, egui::TextFormat::default()));
        }

        paint_hits(&mut pieces, &hits, 0);

        // Покрытие по-прежнему сплошное и по порядку.
        let mut at = 0;
        for (r, _) in &pieces {
            assert_eq!(r.start, at, "дырка или наложение в покрытии");
            at = r.end;
        }
        assert_eq!(at, text.len());
        // Разрез прошёл ровно на границах совпадения: 2 и 6 теперь границы кусков.
        assert!(pieces.iter().any(|(r, _)| r.start == 2));
        assert!(pieces.iter().any(|(r, _)| r.start == 6));
        // Всё, что целиком внутри совпадения, — подсвечено.
        let inside: Vec<_> = pieces
            .iter()
            .filter(|(r, f)| f.background != egui::Color32::TRANSPARENT && r.start >= 2 && r.end <= 6)
            .collect();
        assert!(!inside.is_empty(), "совпадение не подсвечено");
    }

    /// Текущее совпадение палится ярче остальных — иначе глазу не за что
    /// зацепиться, когда их двадцать.
    #[test]
    fn current_hit_is_brighter() {
        let text = "aa bb aa";
        let hits = vec![0..2, 6..8];
        let mut pieces = vec![(0..text.len(), egui::TextFormat::default())];
        paint_hits(&mut pieces, &hits, 1);
        let bg: Vec<_> = pieces
            .iter()
            .filter(|(_, f)| f.background != egui::Color32::TRANSPARENT)
            .map(|(_, f)| f.background)
            .collect();
        assert!(bg.contains(&HIT_FG), "первое совпадение должно быть тусклым");
        assert!(bg.contains(&HIT_CUR_FG), "второе — текущее, должно быть ярким");
    }

    /// Каждый байт исходника попадает в job ровно один раз: если бы секции
    /// пересекались, `job.text` оказался бы длиннее исходника — тот же
    /// инвариант, что и в `layout_job_keeps_every_byte`, но с точной причиной.
    #[test]
    fn sections_do_not_overlap() {
        let text = "# З **ж** и *к*\nвторая\n";
        let job = doc_layout_job(text, &[], 0, 1.0);
        assert_eq!(job.text.len(), text.len());
        // Секций столько, сколько раз мы вызвали append: проверяем хотя бы
        // что заголовок и маркеры разошлись по разным секциям.
        assert!(job.sections.len() > 4, "разметка свелась в одну секцию");
    }

    /// Масштаб меняет кегли, но не текст.
    #[test]
    fn zoom_scales_font_not_text() {
        let text = "текст";
        let small = doc_layout_job(text, &[], 0, 0.5);
        let big = doc_layout_job(text, &[], 0, 2.0);
        assert_eq!(small.text, big.text);
        let sz = |j: &egui::text::LayoutJob| j.sections[0].format.font_id.size;
        assert!((sz(&small) - BODY_PT * 0.5).abs() < 1e-4);
        assert!((sz(&big) - BODY_PT * 2.0).abs() < 1e-4);
    }

    // ── поиск и замена ────────────────────────────────────────────────────

    fn doc_with(text: &str, query: &str) -> Document {
        let mut d = Document::new();
        d.text = text.to_string();
        d.find.query = query.to_string();
        d.find.open = true;
        find_sync(&mut d);
        d
    }

    #[test]
    fn find_counts_all_matches() {
        // Совпадения — **байтовые** диапазоны: «ааа» = 6 байт, не 3.
        let d = doc_with("ааа ббб ааа", "ааа");
        assert_eq!(d.find.matches, vec![0..6, 14..20]);
    }

    /// Правка, не меняющая длину, обязана сдвинуть пересчёт: мимо такой
    /// проверки легла бы подсветка на старых местах.
    #[test]
    fn find_resyncs_after_same_length_edit() {
        let mut d = doc_with("абв", "б");
        assert_eq!(d.find.matches, vec![2..4]); // «б» — второй символ = 2 байт
        d.text = "агв".into(); // длина та же, совпадение исчезло
        touch(&mut d);
        find_sync(&mut d);
        assert!(d.find.matches.is_empty(), "устаревшее совпадение пережило правку");
    }

    /// Пустой запрос не находит ничего, а не всё подряд.
    #[test]
    fn find_empty_query_matches_nothing() {
        let d = doc_with("текст", "");
        assert!(d.find.matches.is_empty());
    }

    /// Навигация циклична в обе стороны.
    #[test]
    fn find_goto_wraps_around() {
        let mut d = doc_with("х х х", "х");
        assert_eq!(d.find.matches.len(), 3);
        find_goto(&mut d, 1);
        assert_eq!(d.find.current, 1);
        find_goto(&mut d, -1);
        assert_eq!(d.find.current, 0);
        find_goto(&mut d, -1); // с начала — в конец
        assert_eq!(d.find.current, 2);
    }

    /// Замена всех вхождений: текст собирается заново, индексы не поезжают.
    #[test]
    fn replace_all_does_not_shift_indices() {
        let mut d = doc_with("ааа ббб ааа", "ааа");
        d.find.replacement = "длинная замена".into();
        find_replace_all(&mut d);
        assert_eq!(d.text, "длинная замена ббб длинная замена");
        // Совпадений больше нет — иначе замена съела бы саму себя.
        assert!(d.find.matches.is_empty());
    }

    /// Замена одного вхождения двигает курсор за вставленный текст,
    /// и следующее «Заменить» работает по уже обновлённым совпадениям.
    #[test]
    fn replace_current_keeps_cursor_after_insert() {
        let mut d = doc_with("х у х", "х");
        d.find.replacement = "длинное".into();
        find_replace_current(&mut d);
        assert_eq!(d.text, "длинное у х");
        // Курсор — сразу за вставленным (char-индексы).
        let end = "длинное".chars().count();
        assert_eq!(d.cursor_fix, Some(end..end));
        // Индексы пересчитаны: второе «х» теперь дальше (байты: «длинное» = 14).
        assert_eq!(d.find.matches, vec![18..20]);
    }

    /// Совпадения ограничены [`MAX_HITS`]: на километровом тексте с частым
    /// запросом раскладка не должна рваться на десятки тысяч секций.
    #[test]
    fn matches_are_capped() {
        let text = "а".repeat(MAX_HITS * 3);
        let d = doc_with(&text, "а");
        assert_eq!(d.find.matches.len(), MAX_HITS);
    }
}
