//! Окно «Файлы»: настоящий проводник по всем дискам машины.
//!
//! Дочерний модуль `app`, а не братский: [`VanguardOSApp::draw_fs_window`] висит
//! на `impl VanguardOSApp` и трогает приватные поля `self.fs` и `self.windows`, а
//! приватность в Rust видна модулю-предку и его потомкам. Из `main.rs` пришлось бы
//! расставлять `pub(crate)` на каждое поле. Та же причина, по которой все
//! помощники `fs_*` — свободные функции: окно вызывает их внутри `show()`, где
//! `&mut self` целиком занят отрисовкой самого окна.
//!
//! С диском оболочка не соприкасается вовсе — ни одного `std::fs`: перечисляет
//! каталоги и читает файлы ядро, здесь живут только состояние запроса и разметка.
//!
//! # Почему IPC идёт в фоне
//! Раньше один [`fs_spawn`] дёргал `ipc_client::call` прямо в кадре рендера, и
//! первое открытие окна при мёртвом ядре клало GUI примерно на 3 секунды —
//! `connect_with_autostart` опрашивает сокет 30×100 мс, — а при зависшем ядре
//! ждал бы таймаута в 30 с. Теперь запрос уходит в отдельный поток, а ответ
//! возвращается каналом и разбирается в [`VanguardOSApp::fs_drain`], который
//! `update()` дренирует **каждый кадр**. Это тот же приём, что у
//! `check_ai_stream`, и та же ловушка: дренаж обязан идти безусловно (иначе
//! результат зависнет до следующего запроса), а `bg_tasks` снимается только
//! после того, как ответ прочитан — иначе egui уснёт с непрочитанным
//! результатом в канале.
//!
//! # Что здесь «как в Windows» (переработка 2026-10-27)
//! - **показываемый список отдельно от ответа ядра**: `entries` — что прислало
//!   ядро (порядок всегда «директории первыми, по алфавиту»), `view` — то, что
//!   рисуем после фильтра «скрытые» и кликов по шапке колонок. Сортировка и
//!   фильтр — чисто состояние окна: IPC они не трогают;
//! - **колонки** «Имя / Тип / Размер / Изменён» + подпись диска и полоса
//!   свободного места на «Этот компьютере» (данные Win32 приходят из ядра);
//! - **адресная строка**: набранный путь уходит в ядро по Enter, синхронизируется
//!   только с ответом (см. [`FsExplorer::addr`]); рядом — **поиск** по текущему
//!   каталогу (чистый фильтр `view`, без IPC, Ctrl+F / ✕ / Escape — очистка);
//! - **контекстное меню строки** (ПКМ) и **клавиши** F5/F2/Delete/Esc/↑↓/Home/End,
//!   Backspace (вверх), Alt+←/→ (история), Alt+D/F4 (адрес), Ctrl+F, Ctrl+C/X/V —
//!   [`fs_keys`], [`fs_delete_rows`], [`fs_sel_move`]; Delete, как и кнопка
//!   «✕ Удалить», работает в два шага — песочницы больше нет;
//! - **окно «Свойства»** (пункт меню и Alt+Enter): свой отдельный `egui::Window`
//!   поверх списка, [`fs_props_window`] — [`fs_props_rows`], строки чистые и
//!   тестируются без окна. Диалог держит **снимок** объекта (см. [`FsProps`]),
//!   поэтому переживает F5 и закрывается своим крестиком;
//! - **буфер обмена** (Ctrl+C/X/V, ПКМ «Вырезать»/«Копировать», кнопка
//!   «⎗ Вставить»): копия уходит в ядро запросом `FsCopy`, перенос — обычным
//!   `FsRename`, буфер гасит **только успешный** перенос ([`fs_clip_settle`]).

use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::{channel, Receiver, TryRecvError};

use super::*;
// Атрибуты нужны основному коду (окно «Свойства»), не только тестам:
// `app.rs` в свой glob-импорт их не включает.
use vanguard_os_lib::ipc::{FS_ATTR_HIDDEN, FS_ATTR_SYSTEM};

/// Высоты рядов задаются явно и не берутся из `ui.available_size_before_wrap()`.
///
/// `ui.horizontal()` — это `left_to_right(Align::Center)`, и при центрировании по
/// поперечной оси egui растягивает рамку ряда на всю высоту окна (layout.rs:611-615).
/// Из-за этого два служебных ряда сверху съедали всё место, ряду «список + редактор»
/// доставалось 18 px, и поле кода обрезалось до 46 px (замер: row size=740x18,
/// ScrollArea раздувалась до 64 из min_scrolled_size). `Align::Min` с фиксированной
/// высотой такого не делает.
const ROW_H: f32 = 30.0;

/// Высота ряда «список каталога + редактор». Сюда же относится предупреждение про
/// `allocate_space(vec2(0.0, _))`: в `left_to_right` он кладёт нулевой прямоугольник
/// на 8 px правее края, и min_rect рос на 8 px каждый кадр, пока окно не упиралось
/// в экран. Высота берётся из этой константы в `fs_panes`.
const PANE_H: f32 = 340.0;

/// Ширина колонки списка **вместе** с полосой прокрутки справа.
const LIST_W: f32 = 500.0;
/// Столько прокрутка забирает у строки: ширина строки списка = `LIST_W - 16`.
const LIST_GUTTER: f32 = 16.0;
/// Высота строки списка и отдельно — шапки колонок.
const LIST_ROW_H: f32 = 21.0;
const HEADER_H: f32 = 24.0;
/// Три правые колонки списка — «Тип» / «Размер» / «Изменён», как у «Проводника».
const COL_TYPE_W: f32 = 76.0;
const COL_SIZE_W: f32 = 66.0;
const COL_DATE_W: f32 = 96.0;

/// Колонки сортировки (значения хранятся в [`FsExplorer::sort_col`]).
const SORT_NAME: u8 = 0;
const SORT_SIZE: u8 = 1;
const SORT_DATE: u8 = 2;
const SORT_TYPE: u8 = 3;

/// Состояние окна «Файлы».
///
/// Здесь лежит последний ответ `FsList` и открытый в редакторе файл — поэтому
/// рисование не делает ни одного `std::fs`.
/// Запись буфера обмена: что и куда клали. `cut` — перенос вместо копии
/// (Ctrl+X / «Вырезать»): при успешной вставке источник удаляется.
#[derive(Clone)]
struct FsClip {
    /// Абсолютные пути источников (их имена в момент копирования берутся из
    /// выделения — буфер не пересчитывается, даже когда человек уходит в другой
    /// каталог: вставка всегда идёт в текущий).
    paths: Vec<String>,
    /// true — вырезание: вставка перемещает и очищает буфер.
    cut: bool,
}

pub(super) struct FsExplorer {
    /// Абсолютный перечисленный каталог; пусто — виртуальный уровень
    /// «Этот компьютер». Ставится **только по ответу ядра**, а не в момент
    /// клика: тогда строка пути всегда совпадает с реально показанным списком,
    /// даже если запрос не прошёл.
    path: String,
    /// Последний список от ядра: порядок уже приведён к «каталоги первыми».
    entries: Vec<FsEntry>,
    /// Основная выбранная запись — имя внутри текущего каталога. По ней
    /// работают одиночные действия (F2, «Свойства», «Админ», двойной клик);
    /// весь набор — [`fs_sel_names`]: `sel` + `extra`. Инвариант: набор
    /// пуст ⇔ `sel == None`, поэтому «что-то выделено» = `sel.is_some()`.
    sel: Option<String>,
    /// Остальные выделенные строки — снятые Ctrl/Shift-кликом, в порядке
    /// кликов. Порядок важен только для того, чтобы при снятии основной
    /// строки новой основной становилась последняя добавленная.
    extra: Vec<String>,
    /// Отсчёт для Shift-кликa: строка, от которой тянется диапазон. Как в
    /// Windows, меняется только обычным и Ctrl-кликом — Shift его держит,
    /// иначе два Shift-кликa подряд сузили бы диапазон до одной строки.
    anchor: Option<String>,
    /// Кто ждёт **второго** клика по «Удалить». Песочницы больше нет, поэтому
    /// один щелчок больше не должен ничего стирать — см. `fs_row_actions`.
    /// Хранит **весь набор**, снятый при первом нажатии: второй нажатие
    /// удалит ровно то, что было выделено, даже если к тому моменту набор
    /// вырос Ctrl-кликом (иначе метка «✓ Точно» врала бы).
    confirm: Option<Vec<String>>,
    /// Открытый файл: его абсолютный путь и содержимое в редакторе.
    file: String,
    code: String,
    /// В редакторе есть правки, которых ещё нет на диске.
    dirty: bool,
    /// Строка ввода для «создать» / «переименовать» и статусная строка.
    input: String,
    status: String,
    /// Последняя операция закончилась ошибкой — статус красим в красный.
    failed: bool,
    /// Список уже запрашивался хотя бы раз: иначе при мёртвом ядре окно
    /// стучалось бы заново на каждой рамке.
    loaded: bool,
    /// Показывать скрытые и системные элементы — то же, что «Вид → Скрытые
    /// элементы» в «Проводнике». Выключено по умолчанию; фильтр живёт здесь,
    /// а не в ядре: ядро отдаёт всё (как `dir /a`), решение — настройка окна.
    show_hidden: bool,
    /// Какой колонкой сортируем показываемый список: [`SORT_NAME`] / … / [`SORT_DATE`].
    ///
    /// Это **UI-состояние, а не приказ ядру**: порядок ответа `FsList` всегда
    /// «директории первыми, по алфавиту» и остаётся дефолтом; шапка колонки
    /// пересобирает только локальный `view`, обратно на диск ничего не пишется.
    sort_col: u8,
    /// Направление сортировки: `false` — по возрастанию (первый клик).
    sort_desc: bool,
    /// Текст поиска: фильтр **текущего** каталога, без IPC и без рекурсии —
    /// как строка поиска в «Проводнике», только по тому, что уже перечислено.
    /// Входит в [`fs_build_view`] наравне с фильтром «скрытые».
    query: String,
    /// Ctrl+F попросил фокус в строку поиска. Применяется при отрисовке
    /// `fs_row_path`: фокус клампится только у уже созданного виджета, а
    /// `fs_keys` отрабатывает **до** отрисовки (см. `draw_fs_window`).
    focus_search: bool,
    /// Alt+D / F4 попросили фокус в адресную строку (и выделить путь целиком,
    /// как в «Проводнике»). Кламп — при отрисовке строки пути: виджета ещё нет
    /// в момент чтения клавиш, тот же приём, что у `focus_search`.
    focus_addr: bool,
    /// Что реально рисуем: `entries` после фильтра «скрытые» и сортировки.
    /// Пересобирается **не каждый кадр**, а только когда меняется вход (новый
    /// листинг, клик по шапке, чекбокс): сортировка сотен строк с
    /// `to_lowercase()` на каждой паре на каждой рамке — пустая трата.
    view: Vec<FsEntry>,
    /// Сколько записей отсеял фильтр «скрытые» — для статусной строки.
    hidden: usize,
    /// Строка адреса, как в «Проводнике»: её можно набирать, Enter уводит в
    /// ядро. Синхронизируется **только с ответом ядра** — иначе посреди набора
    /// текст затирался бы своим же отражением из `path`.
    addr: String,
    /// Куда ведёт «←»: предыдущие каталоги, самый старый в конце.
    hist: Vec<String>,
    /// Куда ведёт «→»: снятые «назадом» шаги, самый свежий в конце.
    ///
    /// Как в Windows: любое **новое** движение (кроме самих ←/→) стирает этот
    /// стек — вперёд некуда, если человек пошёл в другую сторону. Логика
    /// стеков вынесена в [`hist_back`]/[`hist_forward`]/[`hist_push`] — чистые
    /// функции, они же гоняются юнит-тестами без IPC.
    fwd: Vec<String>,
    /// Стрелки ↑/↓ перенесли выделение — следующая отрисовка должна
    /// доскроллить новую строку в кадр (`Response::scroll_to_me`). Флаг, а не
    /// мгновенное действие: прямо в цикле нет реакции на строку, которую ищем.
    scroll_to_sel: bool,
    /// Мутация создала объект и хочет выделить его, но имя появится в списке
    /// только с ответом ядра — отложенный приказ. Снимается в
    /// [`fs_apply_reply`] на первом же листинге: если имя так и не пришло
    /// (создание не удалось), висеть оно не должно.
    sel_pending: Option<String>,
    /// Запрос в полёте. Второй не стартуем — в канале лежит один `Receiver`.
    busy: bool,
    pending: Option<Receiver<FsReply>>,
    /// Остаток массовой операции (удаление/вставка нескольких объектов):
    /// ядро обслуживает запрос по одному, а `busy` держит единственный полёт,
    /// поэтому следующий запрос встаёт сюда и уходит из [`fs_apply_reply`],
    /// когда предыдущий ответил. Пустая очередь = обычный одиночный запрос;
    /// на ошибке очередь вычищается — дальше не тащим полу выполненное.
    queue: Vec<Request>,
    /// Кнопка «Спросить ИИ» попросила панель: готовый вопрос ждёт родителя.
    /// Как и `pending` — это флаг, а не вызов: своя панель у модуля нет.
    ask_ai: Option<String>,
    /// Открытое окно «Свойства»: **снимок** (один объект либо весь набор
    /// выделения) на момент открытия — см. [`FsProps`].
    ///
    /// Снимок, а не ссылка на строку списка: в Windows диалог свойств переживает
    /// обновление каталога и закрывается своим крестиком, а не пропадает вместе
    /// с выделением. Пустой `path` у диска — норма (на «Этот компьютере» пути
    /// нет, сам диск `C:\` и есть путь).
    props: Option<FsProps>,
    /// Буфер обмена проводника (Ctrl+C/X, пункт меню): абсолютный путь
    /// источника и признак «вырезать». Живёт до перезапуска окна — как в
    /// Windows, а не до смены каталога: вставка возможна из другого дерева.
    clip: Option<FsClip>,
    /// Копирование ушло в ядро **как вырезание** — при успехе буфер очистить
    /// (вставка-перенос в Windows гасит исходник, копирование оставляет).
    /// Снимается и на ошибке: неудавшаяся вставка не должна терять буфер.
    clip_cut_on_ok: bool,
    /// Та же счётная дуга, что у шелла: `update()` держит по ней кадр живым,
    /// а панель задач показывает «⚙». Общая именно потому, что счётчик один.
    bg: Arc<AtomicUsize>,
}

impl FsExplorer {
    /// Путь текущего каталога **для показа**: пустая строка, если открыт
    /// виртуальный уровень «Этот компьютер». Родительскому модулю поле `path`
    /// не отдаём — оно приватное и хранит канонический путь с префиксом `\\?\`,
    /// а сравнение с такой строкой запрещено (см. `fs_pretty`): только показ.
    pub(super) fn current_path(&self) -> String {
        if self.path.is_empty() {
            String::new()
        } else {
            fs_pretty(Path::new(&self.path))
        }
    }

    /// `bg` берётся у шелла — это его `Arc`, а не копия: один счётчик на
    /// приложение, иначе индикатор фоновых задач врал бы.
    pub(super) fn new(bg: Arc<AtomicUsize>) -> Self {
        Self {
            path: String::new(),
            entries: Vec::new(),
            sel: None,
            extra: Vec::new(),
            anchor: None,
            confirm: None,
            file: String::new(),
            code: String::new(),
            dirty: false,
            input: String::new(),
            status: String::from("Загрузка…"),
            failed: false,
            loaded: false,
            show_hidden: false,
            sort_col: SORT_NAME,
            sort_desc: false,
            query: String::new(),
            focus_search: false,
            focus_addr: false,
            view: Vec::new(),
            hidden: 0,
            addr: String::new(),
            hist: Vec::new(),
            fwd: Vec::new(),
            scroll_to_sel: false,
            sel_pending: None,
            busy: false,
            pending: None,
            queue: Vec::new(),
            ask_ai: None,
            props: None,
            clip: None,
            clip_cut_on_ok: false,
            bg,
        }
    }
}

// ─── Разговор с ядром: отправка и приём ────────────────────────────────────

/// Тип полезной нагрузки известен уже в момент отправки, поэтому фоновый поток
/// просто раскладывает ответ в нужную ячейку [`FsReply`].
enum FsKind {
    /// `FsList` — применить листинг.
    Listing,
    /// `FsRead` — положить содержимое в редактор.
    Reading,
    /// `FsWrite` — снять флаг правок и показать «Сохранено: …».
    Writing(String),
    /// Остальные мутации: при успехе перечитать каталог. `clear_sel` — после
    /// переименования/удаления, у созданий выделение трогать не нужно.
    Mutating { clear_sel: bool },
    /// `ShellExec` (запуск от администратора): текст результата — в статус,
    /// каталог перечитывать не нужно, список не менялся.
    Status,
}

/// Итог одной задачи: уже разобранный JSON плюс метка, что с ним делать.
enum FsReply {
    List(Result<FsListing, String>),
    Read(Result<FsFile, String>),
    Written { path: String, result: Result<String, String> },
    Mutated { clear_sel: bool, result: Result<String, String> },
    Status(Result<String, String>),
}

/// Превращает текст `Ok` в структуру. Ошибка формата сходится с ошибкой ядра
/// в одну строку — статусная строка окна показывает просто текст.
fn parse_json<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, String> {
    serde_json::from_str(text).map_err(|e| format!("ядро ответило не тем: {}", e))
}

/// Ставит запрос в фон и сразу возвращает управление кадру.
///
/// Возвращает `false`, если запрос не ушёл (в полёте предыдущий) — вызывающему
/// это нужно, чтобы не считать задачу начатой (`loaded` в `draw_fs_window`).
/// `bg_tasks` увеличивается здесь, а уменьшается **в `fs_drain`** уже после
/// прочтения ответа: см. док к модулю.
fn fs_spawn(fs: &mut FsExplorer, req: Request, kind: FsKind) -> bool {
    if fs.busy {
        fs.status = String::from("Предыдущий запрос к ядру ещё идёт…");
        fs.failed = false;
        return false;
    }
    let (tx, rx) = channel();
    fs.busy = true;
    fs.pending = Some(rx);
    fs.status = String::from("Запрос к ядру…");
    fs.failed = false;
    fs.bg.fetch_add(1, Ordering::SeqCst);

    std::thread::spawn(move || {
        let payload: Result<String, String> = match serde_json::to_string(&req) {
            Ok(json) => {
                let reply = crate::ipc_client::call(&json);
                if reply.ok {
                    Ok(reply.text)
                } else {
                    Err(reply.text.trim().to_string())
                }
            }
            Err(e) => Err(format!("не удалось сериализовать запрос: {}", e)),
        };
        let _ = tx.send(match kind {
            FsKind::Listing => FsReply::List(payload.and_then(|t| parse_json(&t))),
            FsKind::Reading => FsReply::Read(payload.and_then(|t| parse_json(&t))),
            FsKind::Writing(path) => FsReply::Written { path, result: payload },
            FsKind::Mutating { clear_sel } => FsReply::Mutated { clear_sel, result: payload },
            FsKind::Status => FsReply::Status(payload),
        });
        // fetch_sub намеренно не здесь — иначе счётчик упал бы раньше, чем
        // fs_drain прочитает ответ, и egui уснул бы с непрочитанным результатом.
    });
    true
}

/// Ставит массовую операцию: первый запрос — в полёт, остальные — в очередь
/// [`FsExplorer::queue`], откуда их разбирает [`fs_apply_reply`] после каждого
/// ответа. Ядро обслуживает запрос за запросом, а `busy` держит единственный
/// полёт — без очереди второй объект ждал бы вечность.
///
/// Возвращает `false`, если запрос не ушёл (занято) — очередь при этом
/// вычищается, иначе она уехала бы в никуда вместе с отказом.
fn fs_spawn_batch(fs: &mut FsExplorer, reqs: Vec<Request>, clear_sel: bool) -> bool {
    let mut it = reqs.into_iter();
    let Some(first) = it.next() else {
        return false;
    };
    fs.queue = it.collect();
    if !fs_spawn(fs, first, FsKind::Mutating { clear_sel }) {
        fs.queue.clear();
        return false;
    }
    true
}

/// Закрывает задачу: полёта больше нет, счётчик фоновых задач возвращён в 0.
fn fs_finish(fs: &mut FsExplorer) {
    fs.busy = false;
    fs.pending = None;
    fs.bg.fetch_sub(1, Ordering::SeqCst);
}

/// Ошибка до разбора ответа (поток умер, не успев отправить).
fn fs_fail(fs: &mut FsExplorer, text: String) {
    fs.status = text;
    fs.failed = true;
}

/// Кладёт ответ в состояние окна. Может **запустить** следующий запрос
/// (перечитывание каталога после успешной мутации) — поэтому вызывается
/// уже после [`fs_finish`], когда `busy` снят.
fn fs_apply_reply(fs: &mut FsExplorer, reply: FsReply) {
    match reply {
        FsReply::List(res) => match res {
            Ok(list) => {
                // Ядро прислало канонический путь — он и есть адрес каталога
                // (регистр, junction, двойные слэши выравниваются там).
                fs.path = list.path;
                fs.entries = list.entries;
                // Строка адреса отражает то, что реально показано, — её источник
                // тоже ответ ядра, а не набранный текст.
                let addr = fs.current_path();
                fs.addr = addr;
                fs_rebuild_view(fs);
                // Отложенный приказ «выделить свежесозданное»: имя уже в
                // списке, применяем и сразу просим доскроллить строку в кадр.
                if let Some(name) = fs.sel_pending.take() {
                    if fs.view.iter().any(|e| e.name == name) {
                        // Приказ «выделить свежесозданное» — набор схлопывается
                        // к нему (как клик без модификаторов).
                        fs.anchor = Some(name.clone());
                        fs.sel = Some(name);
                        fs.extra.clear();
                        fs.scroll_to_sel = true;
                    }
                }
                let status = fs_counts(fs);
                fs.status = status;
                fs.failed = false;
            }
            // Список НЕ чистим: показываем прошлый (он как раз и есть текущий
            // адрес) и красную строку причины — так же ведёт себя и Windows,
            // когда обновить каталог не удалось. Адрес возвращаем к показанному:
            // набранный путь, которого список не достиг, врал бы в строке.
            Err(e) => {
                let addr = fs.current_path();
                fs.addr = addr;
                fs_fail(fs, e);
            }
        },
        FsReply::Read(res) => match res {
            Ok(f) => {
                fs.file = f.path;
                fs.code = f.content;
                fs.dirty = false;
                fs.status = format!("Открыт: {}", fs.file);
                fs.failed = false;
            }
            Err(e) => fs_fail(fs, e),
        },
        FsReply::Written { path, result } => match result {
            Ok(_) => {
                fs.dirty = false;
                fs.status = format!("Сохранено: {}", path);
                fs.failed = false;
            }
            Err(e) => fs_fail(fs, e),
        },
        FsReply::Mutated { clear_sel, result } => match result {
            Ok(_) => {
                // Вставка-перенос дошла — буфер гасит только успех (см. `fs_paste`).
                fs_clip_settle(fs, true);
                if clear_sel {
                    fs_clear_sel(fs);
                }
                // Массовая операция: запросы уже лежат в очереди с посчитанными
                // путями, так что очистка выделения ей не мешает. Следующий
                // уходит вместо листинга — каталог перечитаем, когда всё
                // выполнится (иначе список моргал бы после каждой строки).
                if !fs.queue.is_empty() {
                    let next = fs.queue.remove(0);
                    fs_spawn(fs, next, FsKind::Mutating { clear_sel });
                } else {
                    let path = fs.path.clone();
                    fs_spawn(fs, Request::FsList { path }, FsKind::Listing);
                }
            }
            // Мутация не прошла: выделять нечего — приказ снимаем, иначе он
            // применился бы к чужому листингу при следующем открытии. Буфер
            // при этом остаётся: вырезанное не пропало из-за одной ошибки.
            // Очередь тоже вычищаем: частично выполненная массовая операция
            // останавливается на первой ошибке (F5 покажет, что реально осталось).
            Err(e) => {
                fs.queue.clear();
                fs_clip_settle(fs, false);
                fs.sel_pending = None;
                fs_fail(fs, e);
            }
        },
        // Запуск от администратора: строка хелпера («pid=…») — прямо в статус.
        FsReply::Status(res) => match res {
            Ok(t) => {
                fs.status = format!("Запущено от администратора: {}", t);
                fs.failed = false;
            }
            Err(e) => fs_fail(fs, e),
        },
    }
}

// ─── Пути ───────────────────────────────────────────────────────────────────

/// Абсолютный родитель каталога. `None` — уже на «Этот компьютере».
///
/// У корня диска `Path::parent()` возвращает `None`, и это ровно то, что нужно:
/// `C:\` → виртуальный уровень, а не `C:` (без слэша это относительный путь).
fn fs_parent(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    Some(Path::new(path).parent().map(fs_pretty).unwrap_or_default())
}

/// `canonicalize()` даёт verbatim-путь `\\?\C:\...`; для строки пути и крошек
/// префикс срезаем. Сравнения идут по сырому пути из ответа ядра.
fn fs_pretty(path: &Path) -> String {
    let s = path.display().to_string();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

/// Путь элемента внутри каталога. На «Этот компьютере» каталога нет — там
/// имя элемента уже и есть готовый путь (`C:\`).
fn fs_join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else if dir.ends_with('\\') {
        format!("{}{}", dir, name)
    } else {
        format!("{}\\{}", dir, name)
    }
}

/// Хлебные крошки: абсолютный путь → пары `(подпись, куда вести)`.
///
/// Первый сегмент — диск, и его **путь** пишется с хвостовым слэшем
/// (`C:\`), а подпись — без (`C:`): `Path::new("C:")` на Windows означает
/// «текущий каталог диска C», а не его корень.
fn fs_crumbs(path: &str) -> Vec<(String, String)> {
    if path.is_empty() {
        return vec![(String::from("Этот компьютер"), String::new())];
    }
    // Общие ресурсы (`\\server\share`) отдаются одним куском: ломать их на
    // сегменты негде, а первый сегмент такого пути вообще пустой.
    if path.starts_with("\\\\") {
        let p = path.trim_end_matches('\\').to_string();
        return vec![(p.clone(), p)];
    }
    let mut out: Vec<(String, String)> = Vec::new();
    let mut acc = String::new();
    for part in path.split('\\').filter(|p| !p.is_empty()) {
        if acc.is_empty() {
            acc = format!("{}:\\", part);
            out.push((format!("{}:", part), acc.clone()));
        } else {
            if !acc.ends_with('\\') {
                acc.push('\\');
            }
            acc.push_str(part);
            out.push((part.to_string(), acc.clone()));
        }
    }
    out
}

// ─── Действия над каталогом ────────────────────────────────────────────────

/// Сколько шагов истории держим: как у браузеров, бесконечная история —
/// память на пустом месте (каталоги-то копятся, а не живут в кэше).
const HIST_MAX: usize = 64;

/// Новое движение: история растёт, «вперёд» обнуляется — как в Windows:
/// после перехода по крошке стрелка → гаснет, возвращаться некуда.
///
/// Чистая функция без IPC — ради юнит-тестов (см. модуль тестов внизу).
fn hist_push(hist: &mut Vec<String>, fwd: &mut Vec<String>, path: &str) {
    hist.push(path.to_string());
    if hist.len() > HIST_MAX {
        hist.remove(0);
    }
    fwd.clear();
}

/// Шаг «назад»: снимает целевый путь из истории и запоминает, откуда ушли.
/// `None` — истории нет, нажимать нечего (кнопка при этом и так выключена).
fn hist_back(hist: &mut Vec<String>, fwd: &mut Vec<String>, path: &str) -> Option<String> {
    let prev = hist.pop()?;
    fwd.push(path.to_string());
    Some(prev)
}

/// Шаг «вперёд»: зеркало [`hist_back`] — снимает из «вперёд» и кладёт текущий
/// путь в историю, чтобы ← снова вёл назад.
fn hist_forward(hist: &mut Vec<String>, fwd: &mut Vec<String>, path: &str) -> Option<String> {
    let next = fwd.pop()?;
    hist.push(path.to_string());
    Some(next)
}

/// Переход в каталог: пишет историю и уходит в ядро.
///
/// `fs.path` при этом НЕ трогаем — его обновит ответ [`FsReply::List`], и
/// строка пути не соврёт, если запрос не дойдёт.
fn fs_navigate(fs: &mut FsExplorer, path: &str) {
    if !fs_leave(fs) || fs.path == path {
        return;
    }
    hist_push(&mut fs.hist, &mut fs.fwd, &fs.path);
    fs_clear_sel(fs);
    fs_spawn(fs, Request::FsList { path: path.to_string() }, FsKind::Listing);
}

/// Перечитывает текущий каталог у ядра (кнопка ⟳ и авто-перечитывание
/// после успешной мутации).
fn fs_reload(fs: &mut FsExplorer) {
    let path = fs.path.clone();
    fs_spawn(fs, Request::FsList { path }, FsKind::Listing);
}

/// Назад по истории: текущий каталог уходит в стек «вперёд», чтобы → мог
/// вернуть его обратно.
fn fs_back(fs: &mut FsExplorer) {
    if fs.hist.is_empty() || !fs_leave(fs) {
        return;
    }
    let prev = match hist_back(&mut fs.hist, &mut fs.fwd, &fs.path) {
        Some(p) => p,
        None => return,
    };
    fs_clear_sel(fs);
    fs_spawn(fs, Request::FsList { path: prev }, FsKind::Listing);
}

/// Вперёд по стеку [`FsExplorer::fwd`] — зеркало [`fs_back`].
fn fs_forward(fs: &mut FsExplorer) {
    if fs.fwd.is_empty() || !fs_leave(fs) {
        return;
    }
    let next = match hist_forward(&mut fs.hist, &mut fs.fwd, &fs.path) {
        Some(p) => p,
        None => return,
    };
    fs_clear_sel(fs);
    fs_spawn(fs, Request::FsList { path: next }, FsKind::Listing);
}

/// Вверх на каталог.
fn fs_up(fs: &mut FsExplorer) {
    let parent = fs_parent(&fs.path);
    if let Some(p) = parent {
        fs_navigate(fs, &p);
    }
}

/// Войти в подкаталог.
fn fs_enter(fs: &mut FsExplorer, dir: &str) {
    let target = fs_join(&fs.path, dir);
    fs_navigate(fs, &target);
}

/// Уход из каталога или на другой файл. Если в редакторе несохранённые правки,
/// переход отклоняется — иначе текст потерялся бы молча.
fn fs_leave(fs: &mut FsExplorer) -> bool {
    if fs.dirty {
        fs.status = String::from("Сначала SAVE — иначе правки в редакторе потеряются.");
        fs.failed = true;
        return false;
    }
    fs.file.clear();
    fs.code.clear();
    true
}

/// Открыть файл в редакторе.
fn fs_open_file(fs: &mut FsExplorer, name: &str) {
    if !fs_leave(fs) {
        return;
    }
    let path = fs_join(&fs.path, name);
    fs_spawn(fs, Request::FsRead { path }, FsKind::Reading);
}

/// Расширение текстовое — файл остаётся во встроенном редакторе. Список
/// закрытый, а не «всё, что читается как UTF-8»: бинарник с расширением .txt
/// ядро и так отклоняет, а расширение вида `.xyz` вряд ли кто откроет
/// просмотрщиком. Файл без точки и dotfile (.gitignore) — тоже текст.
fn fs_text_ext(name: &str) -> bool {
    const TEXT: [&str; 12] = [
        "txt", "md", "log", "json", "csv", "toml", "ini", "cfg", "conf", "rs", "py", "ps1",
    ];
    match name.rsplit_once('.') {
        None => true,
        Some(("", _)) => true,
        Some((_, ext)) => TEXT.contains(&ext.to_ascii_lowercase().as_str()),
    }
}

/// Открыть файл обработчиком системы (на Windows `explorer.exe` → ShellExecute).
/// Ядро про этот клик не знает, поэтому статус пишем сами, минуя IPC.
fn fs_launch_external(fs: &mut FsExplorer, name: &str) {
    let path = fs_join(&fs.path, name);
    match sys_open(&path) {
        Ok(()) => {
            fs.failed = false;
            fs.status = format!("Открыто системой: {}", name);
        }
        Err(e) => {
            fs.failed = true;
            fs.status = format!("{} — {}", name, e);
        }
    }
}

/// Записать открытый файл обратно.
///
/// `Request::FsWrite` перезаписывает целиком — это его назначение: это путь
/// SAVE. Создание нового файла делает `fs_btn_create` с [`Request::FsCreate`].
fn fs_save(fs: &mut FsExplorer) {
    if fs.file.is_empty() {
        fs.status = String::from("Файл не открыт.");
        fs.failed = true;
        return;
    }
    let path = fs.file.clone();
    let content = fs.code.clone();
    fs_spawn(fs, Request::FsWrite { path: path.clone(), content }, FsKind::Writing(path));
}

/// «＋ Папка» одной кнопкой: свободное имя («Новая папка», «Новая папка (2)»
/// …), оно же уходит в строку ввода — чтобы F2-сценарий переименования был
/// под рукой. Выделение отложенно (`sel_pending`): применится, когда список
/// придёт от ядра. Общий код трёх входов: кнопка, пустое место меню и
/// Ctrl+Shift+N.
///
/// На «Этот компьютере» молчит — там создавать некуда (как и кнопка).
fn fs_new_folder(fs: &mut FsExplorer) {
    if fs.path.is_empty() || fs.busy {
        return;
    }
    let name = fs_unused_name(&fs.view, "Новая папка");
    fs.input = name.clone();
    fs.sel_pending = Some(name.clone());
    let path = fs_join(&fs.path, &name);
    fs_spawn(fs, Request::FsMkdir { path }, FsKind::Mutating { clear_sel: false });
}

/// Общая валидация строки ввода: пустое имя — ошибка в статус и `None`,
/// иначе — готовое имя. Три кнопки делили этот же текст с разной подсказкой.
fn fs_named_input(fs: &mut FsExplorer, prompt: &str) -> Option<String> {
    let name = fs.input.trim();
    if name.is_empty() {
        fs.status = prompt.to_string();
        fs.failed = true;
        return None;
    }
    Some(name.to_string())
}

// ─── Показываемый список: фильтр «скрытые» и сортировка ─────────────────────

/// Пересобирает `view` из `entries`. Зовётся на каждый новый листинг, клик по
/// шапке колонки, переключение чекбокса «скрытые» и **каждый символ** поиска —
/// не на каждый кадр.
///
/// Заодно вычищает выделение: строка, которой больше нет в показанном списке,
/// не должна остаться ни в `sel`, ни в `extra`, ни в якоре — над невидимым
/// объектом нельзя действовать, а якорь протянул бы следующий Shift-клик
/// диапазон по чужим именам.
fn fs_rebuild_view(fs: &mut FsExplorer) {
    let (view, hidden) =
        fs_build_view(&fs.entries, fs.show_hidden, fs.sort_col, fs.sort_desc, &fs.query);
    fs.view = view;
    fs.hidden = hidden;
    fs_prune_sel(fs);
}

/// Отбрасывает из выделения то, чего больше нет в `view` (см.
/// [`fs_rebuild_view`]), и снимает метку удаления, если набор изменился:
/// второй Delete обязан удалять ровно то, что видел человек при первом.
fn fs_prune_sel(fs: &mut FsExplorer) {
    let visible = |n: &str| fs.view.iter().any(|e| e.name == n);
    if fs.anchor.as_deref().is_some_and(|a| !visible(a)) {
        fs.anchor = None;
    }
    if fs.sel.as_deref().is_some_and(|s| !visible(s)) {
        fs.sel = None;
    }
    if !fs.extra.is_empty() {
        fs.extra.retain(|n| visible(n));
        // Инвариант набора: `sel` есть ⇔ набор непуст (см. `fs_select`).
        if fs.sel.is_none() && !fs.extra.is_empty() {
            fs.sel = Some(fs.extra.remove(0));
        }
    }
    let mismatch = fs.confirm.as_ref().is_some_and(|c| *c != fs_sel_names(fs));
    if mismatch {
        fs.confirm = None;
    }
}

/// Поиск изменился (ввод символа, ✕ или Ctrl+F-очистка): пересобрать вид и,
/// если выделенная строка в новый вид не попала, снять выделение — цель,
/// которой не видно, нельзя оставлять под Delete/F2 (делает
/// [`fs_prune_sel`], которую зовёт [`fs_rebuild_view`]). Счётчик обновляется
/// тоже здесь: статус обязан называть число **показанных** совпадений.
fn fs_query_changed(fs: &mut FsExplorer) {
    fs_rebuild_view(fs);
    let status = fs_counts(fs);
    fs.status = status;
    fs.failed = false;
}

/// Чистая сборка вида: фильтр скрытых → поиск по имени → сортировка. Вынесена
/// из [`fs_rebuild_view`] отдельной функцией ради юнит-тестов — здесь нет ни
/// egui, ни IPC, только вход и выход.
///
/// Директории **всегда** первыми — как гарантирует ядро и как показывает
/// «Проводник»; направление `desc` меняет порядок только внутри каждой группы,
/// иначе перевёрнутый список по алфавиту начинался бы с файлов.
///
/// `query` — подстрока имени без учёта регистра (пустой запрос = фильтр
/// выключен); рекурсии нет — ищем только по тому, что уже перечислено.
///
/// Ключ имени — `to_lowercase()` (как у ядра), а не `to_uppercase()`: сравнивать
/// нужно регистронезависимо, а регистр «ё»/«Ё» обе функции ведут одинаково.
/// Стабильная сортировка сохраняет порядок ядра при равных ключах.
fn fs_build_view(
    entries: &[FsEntry],
    show_hidden: bool,
    col: u8,
    desc: bool,
    query: &str,
) -> (Vec<FsEntry>, usize) {
    let hidden = entries.iter().filter(|e| e.is_secret()).count();
    let q = query.to_lowercase();
    let mut keyed: Vec<(String, FsEntry)> = entries
        .iter()
        .filter(|e| (show_hidden || !e.is_secret()) && (q.is_empty() || e.name.to_lowercase().contains(&q)))
        // Ключ — то, по чему сравниваем «в лоб» (кроме размера и даты: у них
        // свои поля). Для колонки «Тип» ключом служит подпись строки — тогда
        // «Папка» и «TXT-файл» сортируются словами, а не байтами имени.
        .map(|e| {
            let key = match col {
                SORT_TYPE => fs_fmt_type(e).to_lowercase(),
                _ => e.name.to_lowercase(),
            };
            (key, e.clone())
        })
        .collect();
    keyed.sort_by(|a, b| {
        // b.is_dir.cmp(&a.is_dir) — уже «директории первыми»: true > false.
        let group = b.1.is_dir.cmp(&a.1.is_dir);
        let ord = match col {
            SORT_SIZE => a.1.size.cmp(&b.1.size),
            SORT_DATE => a.1.mtime.cmp(&b.1.mtime),
            _ => a.0.cmp(&b.0),
        };
        group.then(if desc { ord.reverse() } else { ord })
    });
    (keyed.into_iter().map(|(_, e)| e).collect(), hidden)
}

/// Русское склонение счётного слова: «1 объект / 2 объекта / 5 объектов».
/// Ловушка-стандарт: 11–14 не склоняются, поэтому сначала проверяется
/// последняя сотня, и только потом — последняя цифра.
fn fs_plural<'a>(n: usize, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let d10 = n % 10;
    let d100 = n % 100;
    if d10 == 1 && d100 != 11 {
        one
    } else if (2..=4).contains(&d10) && !(12..=14).contains(&d100) {
        few
    } else {
        many
    }
}

/// Статусная строка: сколько объектов показано, сколько фильтр прячет и — при
/// активном поиске — сколько совпадений осталось. Скрытые считаются всегда:
/// иначе при выключенном фильтре окно молчало бы о том, что половина каталога
/// спрятана (в «Проводнике» это число тоже есть).
fn fs_counts(fs: &FsExplorer) -> String {
    let n = fs.view.len();
    let mut text = if fs.query.is_empty() {
        format!("{} {}", n, fs_plural(n, "объект", "объекта", "объектов"))
    } else {
        format!(
            "{} {} по запросу «{}»",
            n,
            fs_plural(n, "совпадение", "совпадения", "совпадений"),
            fs.query
        )
    };
    if !fs.show_hidden && fs.hidden > 0 {
        text.push_str(&format!(
            ", ещё {}",
            fs_plural(fs.hidden, "скрытый", "скрытых", "скрытых")
        ));
    }
    text
}

/// Свободное имя для нового объекта в текущем списке — как Windows при
/// «Создать папку»: «Новая папка», «Новая папка (2)», «(3)» … Регистр не
/// важен, сравнение идёт по нижнему регистру (имена бывают русскими, поэтому
/// `eq_ignore_ascii_case` тут не годится).
///
/// Кандидатов на два больше, чем занятых имён может быть в списке, — цикл
/// ограничен `view.len() + 2` и обязан найти свободное место (голубиный
/// принцип); отдельная ветка после цикла — формальность для компилятора.
fn fs_unused_name(view: &[FsEntry], base: &str) -> String {
    let taken = |n: &str| {
        let l = n.to_lowercase();
        view.iter().any(|e| e.name.to_lowercase() == l)
    };
    for i in 1..=(view.len() + 2) {
        let cand = if i == 1 {
            base.to_string()
        } else {
            format!("{} ({})", base, i)
        };
        if !taken(&cand) {
            return cand;
        }
    }
    format!("{} ({})", base, view.len() + 2)
}

// ─── Множественное выделение ───────────────────────────────────────────────

/// Снять выделение целиком: основная строка, набор, якорь и метку удаления.
/// Одна точка правды — иначе где-нибудь незаметно останется якорь, от которого
/// следующий Shift-клик протянет диапазон из прошлого каталога.
fn fs_clear_sel(fs: &mut FsExplorer) {
    fs.sel = None;
    fs.extra.clear();
    fs.anchor = None;
    fs.confirm = None;
}

/// Все выделенные имена, **видимые** в текущем показанном списке: основная
/// строка первыми, затем `extra` в порядке кликов, без дублей. Строка, ушедшая
/// под фильтр или из другой папки, в набор не попадает — над невидимым
/// объектом действовать нельзя (то же правило, что для одного `sel`).
///
/// Инвариант набора: пусто ⇔ `sel == None` (см. [`fs_select`]).
///
/// Чистая функция (без рендера и IPC) — гоняется юнит-тестами.
fn fs_sel_names(fs: &FsExplorer) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |n: &String| {
        if fs.view.iter().any(|e| &e.name == n) && !out.contains(n) {
            out.push(n.clone());
        }
    };
    if let Some(s) = &fs.sel {
        push(s);
    }
    for n in &fs.extra {
        push(n);
    }
    out
}

/// Строка `name` в наборе выделения? Чистая обёртка над [`fs_sel_names`] —
/// ей пользуются отрисовка строк и меню.
fn fs_is_selected(fs: &FsExplorer, name: &str) -> bool {
    fs_sel_names(fs).iter().any(|n| n == name)
}

/// Клик по строке `idx` показанного списка `names` — вся логика множественного
/// выделения, как в «Проводнике»:
///
/// - **обычный клик**: выделение схлопывается к строке, якорь = она же;
/// - **Ctrl**: переключить строку в наборе — добавленная становится основной
///   и якорем, снятая основная перекладывается последней из набора (или
///   опустошает его), снятая неосновная просто уходит;
/// - **Shift**: диапазон от якоря до кликнутой (в обе стороны), якорь не
///   меняется; якоря нет — как обычный клик.
///
/// Возвращает `(sel, extra, anchor)`. Чистая функция — юнит-тесты гоняют её
/// без окна, без IPC и без `FsExplorer` вообще.
fn fs_select(
    names: &[&str],
    sel: Option<String>,
    mut extra: Vec<String>,
    anchor: Option<String>,
    idx: usize,
    ctrl: bool,
    shift: bool,
) -> (Option<String>, Vec<String>, Option<String>) {
    let Some(clicked) = names.get(idx).map(|s| s.to_string()) else {
        // Клик за пределами списка (гонка с перерисовкой) — ничего не меняем.
        return (sel, extra, anchor);
    };
    if shift {
        let base = anchor
            .as_deref()
            .and_then(|a| names.iter().position(|n| *n == a));
        let Some(base) = base else {
            // Без якоря Shift ведёт себя как обычный клик — как и в Windows,
            // где расширение начинается только от последнего «обычного» клика.
            return (Some(clicked.clone()), Vec::new(), Some(clicked));
        };
        let (lo, hi) = if base <= idx { (base, idx) } else { (idx, base) };
        let range: Vec<String> = names[lo..=hi].iter().map(|s| s.to_string()).collect();
        let mut rest: Vec<String> = range.into_iter().filter(|n| *n != clicked).collect();
        rest.shrink_to_fit();
        return (Some(clicked), rest, anchor);
    }
    if ctrl {
        if sel.as_deref() == Some(clicked.as_str()) {
            // Снятие основной: её место занимает последняя добавленная.
            let next = extra.pop();
            let anchor = if anchor.as_deref() == Some(clicked.as_str()) {
                next.clone().or_else(|| extra.last().cloned())
            } else {
                anchor
            };
            return (next, extra, anchor);
        }
        if let Some(pos) = extra.iter().position(|n| *n == clicked) {
            extra.remove(pos);
            let anchor = if anchor.as_deref() == Some(clicked.as_str()) {
                sel.clone()
            } else {
                anchor
            };
            return (sel, extra, anchor);
        }
        // Добавление: кликнутая становится основной, прежний набор уходит в
        // `extra` — порядок кликов сохраняется.
        let mut rest = extra;
        if let Some(old) = sel {
            rest.push(old);
        }
        return (Some(clicked.clone()), rest, Some(clicked));
    }
    (Some(clicked.clone()), Vec::new(), Some(clicked))
}

/// Правый клик (или пункт меню) по строке **вне** набора: как в Windows, набор
/// схлопывается к этой строке — иначе «Переименовать»/«Удалить» из меню
/// сработали бы по чужому выделению. Строка уже в наборе? Набор не трогаем:
/// вырезать/удалить можно и всё выделение сразу.
fn fs_focus_row(fs: &mut FsExplorer, name: &str) {
    if fs_is_selected(fs, name) {
        return;
    }
    fs.sel = Some(name.to_string());
    fs.extra.clear();
    fs.anchor = Some(name.to_string());
    fs.confirm = None;
}

/// Что выбрано — для статусной строки, как в «Проводнике» («1 элемент выбрано,
/// 4.5 КБ»). `None`, если выделения нет или его уже нет в показанном списке
/// (после смены каталога выделение чистится, так что «призрака» не бывает —
/// но и на чужое имя статус не врёт).
///
/// Чистая функция (без рендера и IPC) — гоняется юнит-тестами.
fn fs_sel_info(fs: &FsExplorer) -> Option<String> {
    let names = fs_sel_names(fs);
    if names.is_empty() {
        return None;
    }
    // Одиночное выделение — прежняя строка, байт-в-байт (так её ловят тесты
    // и так привык статус в «Проводнике»).
    if names.len() == 1 {
        let name = &names[0];
        let e = fs.view.iter().find(|e| &e.name == name)?;
        let detail = if e.is_drive() {
            format!("{} · свободно {} из {}", e.drive_kind(), fs_bytes(e.free), fs_bytes(e.total))
        } else if e.is_dir {
            String::from("папка")
        } else {
            fs_bytes(e.size)
        };
        return Some(format!("«{}» — {}", name, detail));
    }
    // Множественное: число объектов и сумма размеров файлов. Папки в сумму
    // не входят — их размер у нас не считается, а врать «0 Б» хуже отсутствия.
    let mut bytes = 0u64;
    for n in &names {
        if let Some(e) = fs.view.iter().find(|e| &e.name == n) {
            if !e.is_dir {
                bytes += e.size;
            }
        }
    }
    let mut text = format!(
        "{} {}",
        names.len(),
        fs_plural(names.len(), "объект", "объекта", "объектов")
    );
    if bytes > 0 {
        text.push_str(&format!(" · {}", fs_bytes(bytes)));
    }
    Some(text)
}

// ─── Клавиши окна ───────────────────────────────────────────────────────────

/// Клавиши «Файлов»: F5 — обновить, F2 — имя в строку ввода, Delete — удалить
/// (в два шага), Esc — снять выделение, ↑/↓ — перенос выделения,
/// Shift+↑/↓ — расширение набора, Home/End — на крайние строки,
/// Backspace — вверх, Alt+←/→ — история, Ctrl+F — фокус в строку поиска,
/// Ctrl+A — выделить всё, Ctrl+Shift+N — новая папка, Alt+D/F4 — фокус в адрес,
/// Ctrl+C/X/V — буфер обмена, Alt+Enter — свойства выделенного, буквенно-цифровой
/// ввод — type-ahead (прыжок к следующему имени на эту букву).
///
/// Гейт двойной, как в `sheets_keys` (`src/app/sheets.rs`): курсор над окном **и**
/// `!ctx.wants_keyboard_input()` — иначе Delete стёр бы выделенное, пока
/// человек правит адресную строку или открытый файл. События **потребляются**
/// (`consume_key`) до отрисовки строк, чтобы ни одна клавиша не досталась
/// ещё и TextEdit'у.
///
/// Enter намеренно не входит: его в начале `update()` перехватывает глобальный
/// хоткей стола («фокус терминала»), и свой обработчик конфликтовал бы — один
/// Enter открыл бы файл **и** увёл фокус в терминал. Открытие — двойной клик,
/// путь — адресная строка (там Enter работает, его глобальный хоткей не ест:
/// фокус в поле делает `wants_keyboard_input()` истиной).
///
/// Контекстное меню строк — отдельная ветка, см. `fs_pane_list`.
fn fs_keys(ctx: &egui::Context, fs: &mut FsExplorer, win_rect: egui::Rect) {
    let over = ctx
        .input(|i| i.pointer.hover_pos())
        .is_some_and(|p| win_rect.contains(p));
    if !over || ctx.wants_keyboard_input() {
        return;
    }
    let mut refresh = false;
    let mut rename = false;
    let mut del = false;
    let mut esc = false;
    let mut up = false;
    let mut down = false;
    let mut home = false;
    let mut end = false;
    let mut find = false;
    let mut props = false;
    let mut clip_copy = false;
    let mut clip_cut = false;
    let mut clip_paste = false;
    let mut bksp = false;
    let mut hist_back = false;
    let mut hist_fwd = false;
    let mut addr_focus = false;
    let mut select_all = false;
    let mut shift_up = false;
    let mut shift_down = false;
    let mut new_folder = false;
    let mut jump: Option<char> = None;
    ctx.input_mut(|i| {
        refresh = i.consume_key(egui::Modifiers::NONE, egui::Key::F5);
        rename = i.consume_key(egui::Modifiers::NONE, egui::Key::F2);
        del = i.consume_key(egui::Modifiers::NONE, egui::Key::Delete);
        esc = i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
        up = i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp);
        down = i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown);
        // Shift+стрелка — расширение набора (модификатор обязан быть ровно
        // SHIFT: `consume_key` сравнивает модификаторы точно, и голая стрелка
        // выше не перехватит эту комбинацию).
        shift_up = i.consume_key(egui::Modifiers::SHIFT, egui::Key::ArrowUp);
        shift_down = i.consume_key(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
        home = i.consume_key(egui::Modifiers::NONE, egui::Key::Home);
        end = i.consume_key(egui::Modifiers::NONE, egui::Key::End);
        // Backspace — «на уровень выше», как в «Проводнике» и браузерах.
        // Гейт сверху (`!wants_keyboard_input`) не даёт съесть стирание
        // символа в адресной строке или редакторе.
        bksp = i.consume_key(egui::Modifiers::NONE, egui::Key::Backspace);
        // Alt+←/→ — история, как в браузерах; те же стеки, что у кнопок ←/→
        // и крошек, поэтому поведение ничем не отличается от клика.
        hist_back = i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowLeft);
        hist_fwd = i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowRight);
        // Alt+D (проводник) и F4 (проводник/браузеры) — фокус в адрес. F4 без
        // модификатора намеренно: Alt+F4 закрывает окно на уровне ОС и сюда
        // никогда не доходит.
        addr_focus = i.consume_key(egui::Modifiers::ALT, egui::Key::D)
            || i.consume_key(egui::Modifiers::NONE, egui::Key::F4);
        // COMMAND = Ctrl на Windows: как в «Проводнике», фокус в поиск.
        find = i.consume_key(egui::Modifiers::COMMAND, egui::Key::F);
        // Буфер обмена — те же сочетания, что в проводнике. Гейт сверху
        // (`!wants_keyboard_input`) значит: пока фокус в адресной строке или
        // редакторе, Ctrl+C копирует **текст** поля, а не файл — как в Windows.
        clip_copy = i.consume_key(egui::Modifiers::COMMAND, egui::Key::C);
        clip_cut = i.consume_key(egui::Modifiers::COMMAND, egui::Key::X);
        clip_paste = i.consume_key(egui::Modifiers::COMMAND, egui::Key::V);
        // Ctrl+A — весь показанный список (применение ниже, после потребления).
        select_all = i.consume_key(egui::Modifiers::COMMAND, egui::Key::A);
        // Ctrl+Shift+N — «создать папку», горячая клавиша «Проводника».
        new_folder = i.consume_key(
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            egui::Key::N,
        );
        // Alt+Enter — «Свойства», как в проводнике. Модификатор обязан быть
        // ровно ALT: без этого строка перехватила бы и голый Enter. Чтение
        // глобального хоткея стола идёт **до** окон, но оно тоже пропускает
        // Alt+Enter (см. `desktop.rs::handle_hotkeys`) — иначе хоткей увёл бы
        // фокус в терминал раньше, чем мы успели бы съесть событие.
        props = i.consume_key(egui::Modifiers::ALT, egui::Key::Enter);
        // Type-ahead: буквенно-цифровой символ без Ctrl/Alt — «прыжок к
        // первой букве имени». События — `Event::Text` (egui не имеет
        // отдельных Key::A…Z), берём последнее за кадр: быстрый набор двух
        // букв оставит последнюю. Модификаторы отсекаются здесь же: фокуса
        // в TextEdit у нас уже нет (гейт сверху), а Ctrl+C/Ctrl+… текстом
        // в `events` не приходят вовсе — проверка нужна против Alt.
        if !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.command {
            for ev in i.events.iter().rev() {
                if let egui::Event::Text(s) = ev {
                    if let Some(c) = s.chars().find(|c| c.is_alphanumeric()) {
                        jump = Some(c);
                        break;
                    }
                }
            }
        }
    });

    if refresh {
        fs_reload(fs); // занятость проверяет `fs_spawn`, статус сам скажет
    }
    if esc {
        // Снимает и выделение (весь набор с якорем), и метку удаления —
        // как «Отмена» в Windows.
        fs_clear_sel(fs);
    }
    if rename {
        if let Some(name) = fs.sel.clone() {
            fs.input = name.clone();
            fs.status = format!("Новое имя для «{}» — в строке ввода, затем «→ Переименовать».", name);
            fs.failed = false;
        }
    }
    if del {
        fs_delete_rows(fs, &fs_sel_names(fs));
    }
    if up || down {
        fs_sel_move(fs, if up { -1 } else { 1 });
    }
    if shift_up || shift_down {
        // Shift+↑/↓ тянет диапазон от якоря вместо схлопывания набора.
        fs_sel_extend(fs, if shift_up { -1 } else { 1 });
    }
    if home || end {
        fs_sel_edge(fs, end);
    }
    if bksp {
        // «На уровень выше»: на «Этот компьютере» родителя нет — `fs_up`
        // молча ничего не делает (как и кнопка ↑).
        fs_up(fs);
    }
    if hist_back {
        fs_back(fs);
    }
    if hist_fwd {
        fs_forward(fs);
    }
    if addr_focus {
        // Кламп (вместе с выделением пути) — при отрисовке строки адреса.
        fs.focus_addr = true;
    }
    if find {
        // Кламп фокуса будет при отрисовке строки пути — здесь виджета ещё
        // нет, `fs_keys` отрабатывает раньше (см. `draw_fs_window`).
        fs.focus_search = true;
    }
    if props {
        // Без выделения — тихо: в Windows Alt+Enter на пустом месте тоже
        // ничего не делает. С набором открывается сводный диалог —
        // `fs_props_open_sel` (свойства всего выделения, как в проводнике).
        fs_props_open_sel(fs);
    }
    // Ctrl+C/X/V — в том же порядке, что и в «Проводнике»: копирование
    // оставляет буфер, перенос гасит его при успешной вставке (`fs_paste`).
    // Оба работают по **всему** набору выделения.
    if clip_copy {
        fs_copy_path(fs, false);
    }
    if clip_cut {
        fs_copy_path(fs, true);
    }
    if clip_paste {
        fs_paste(fs);
    }
    if select_all {
        // Ctrl+A — всё показанное (именно показанное: скрытое и отфильтрованное
        // в набор не попадает, как и в проводнике с активным поиском).
        let names: Vec<String> = fs.view.iter().map(|e| e.name.clone()).collect();
        if !names.is_empty() {
            fs.anchor = Some(names[0].clone());
            fs.sel = Some(names[0].clone());
            fs.extra = names.into_iter().skip(1).collect();
            fs.confirm = None;
        }
    }
    if new_folder {
        // Ctrl+Shift+N: внутри каталога создаёт, на «Этот компьютере» молчит
        // (`fs_new_folder`), как и кнопка.
        fs_new_folder(fs);
    }
    if let Some(ch) = jump {
        // Последний обработчик в кадре: схлопывает набор к строке, чьё имя
        // начинается с `ch`, и доскролливает её — см. `fs_sel_first_char`.
        fs_sel_first_char(fs, ch);
    }
}

/// Массовое удаление: весь набор `names` — в очередь [`FsExplorer::queue`],
/// как только горит метка `confirm` (второй Delete/кнопка). Ядро отвечает по
/// одному запросу, дальше очередь разбирает [`fs_apply_reply`].
///
/// Первый вызов только метит (и красит кнопку в «✓ Точно …»), второй —
/// выполняет; отмена — Esc, смена выделения или [`fs_prune_sel`].
fn fs_delete_rows(fs: &mut FsExplorer, names: &[String]) {
    if names.is_empty() {
        return;
    }
    if fs.confirm.as_deref() == Some(names) {
        fs.confirm = None;
        let reqs = names
            .iter()
            .map(|n| Request::FsDelete {
                path: fs_join(&fs.path, n),
            })
            .collect();
        fs_spawn_batch(fs, reqs, true);
    } else if !fs.busy {
        fs.confirm = Some(names.to_vec());
        fs.status = format!(
            "Delete ещё раз — удалить {}.",
            fs_sel_phrase(names)
        );
        fs.failed = false;
    }
}

/// Обращение к набору для статусной строки: ««a»», ««a» и «b»» либо
/// «N объектов» на длинном списке (перечислять десятки имён — только шум).
fn fs_sel_phrase(names: &[String]) -> String {
    match names.len() {
        0 => String::from("ничего"),
        1 => format!("«{}»", names[0]),
        2 => format!("«{}» и «{}»", names[0], names[1]),
        n => format!("{} {}", n, fs_plural(n, "объект", "объекта", "объектов")),
    }
}

/// Копировать путь/спросить ИИ — в буфер обмена шлются **все выделенные пути**
/// одним списком: Ctrl+C в проводнике работает ровно так. Пустое выделение —
/// тихий no-op (сочетание могло прийти, пока курсор уже ушёл со списка).
fn fs_copy_path(fs: &mut FsExplorer, cut: bool) {
    let names = fs_sel_names(fs);
    if names.is_empty() {
        return;
    }
    fs_clip_set(fs, &names, cut);
}

/// Type-ahead: индекс первой строки `view`, чьё имя начинается с `ch`
/// (без учёта регистра — латиница и кириллица), если искать **после** `cur`
/// с закольцовкой. Кликнутая строка ищется последней: нажатие буквы остаётся
/// на ней, когда она — единственное совпадение (как в «Проводнике»).
fn fs_sel_by_char(view: &[FsEntry], cur: Option<usize>, ch: char) -> Option<usize> {
    let n = view.len();
    if n == 0 {
        return None;
    }
    let start = cur.map_or(0, |i| (i + 1) % n);
    for k in 0..n {
        let i = (start + k) % n;
        let Some(first) = view[i].name.chars().next() else {
            continue; // пустое имя (не бывает, но пускать его дальше — даром)
        };
        if first.to_lowercase().eq(ch.to_lowercase()) {
            return Some(i);
        }
    }
    None
}

/// Прыжок по первой букве — схлопывает набор к найденной строке, как в
/// «Проводнике» (не растит диапазон: type-ahead — навигация, а не выделение).
fn fs_sel_first_char(fs: &mut FsExplorer, ch: char) {
    let cur = fs
        .view
        .iter()
        .position(|e| fs.sel.as_deref() == Some(e.name.as_str()));
    let Some(idx) = fs_sel_by_char(&fs.view, cur, ch) else {
        return;
    };
    let before = fs_sel_names(fs);
    fs.anchor = Some(fs.view[idx].name.clone());
    fs.sel = Some(fs.view[idx].name.clone());
    fs.extra.clear();
    if fs_sel_names(fs) != before {
        fs.confirm = None;
    }
    fs.scroll_to_sel = true;
}

/// Перенос выделения по **показанному** виду, а не по `entries`: порядок
/// решает сортировка, а выделение живёт в том, что человек сейчас видит.
/// Нет выделения — стрелки встают на крайний элемент (↑ — на последний).
fn fs_sel_move(fs: &mut FsExplorer, dir: i32) {
    if fs.view.is_empty() {
        return;
    }
    let last = fs.view.len() - 1;
    let cur = fs
        .view
        .iter()
        .position(|e| fs.sel.as_deref() == Some(e.name.as_str()));
    let next = match cur {
        None => if dir < 0 { last } else { 0 },
        Some(i) => (i as i32 + dir).clamp(0, last as i32) as usize,
    };
    fs_sel_at(fs, next);
}

/// Shift+стрелка — **расширение** набора, как в «Проводнике»: целевая строка
/// не схлопывает выделение, а тянется диапазоном от якоря
/// ([`fs_select`], ветка `shift`). Шаг считается от текущей основной строки,
/// а не от якоря — иначе повторные Shift+↓ двигались бы по кругу между
/// якорём и хвостом. Выделения нет — стрелка просто встаёт на крайний элемент.
fn fs_sel_extend(fs: &mut FsExplorer, dir: i32) {
    if fs.view.is_empty() {
        return;
    }
    let last = fs.view.len() - 1;
    let names: Vec<&str> = fs.view.iter().map(|e| e.name.as_str()).collect();
    let cur = fs
        .sel
        .as_ref()
        .and_then(|s| names.iter().position(|n| *n == s.as_str()));
    let idx = match cur {
        None => if dir < 0 { last } else { 0 },
        Some(i) => (i as i32 + dir).clamp(0, last as i32) as usize,
    };
    let before = fs_sel_names(fs);
    let (sel, extra, anchor) = fs_select(
        &names,
        fs.sel.clone(),
        fs.extra.clone(),
        fs.anchor.clone(),
        idx,
        false,
        true,
    );
    fs.sel = sel;
    fs.extra = extra;
    fs.anchor = anchor;
    if fs_sel_names(fs) != before {
        fs.confirm = None;
    }
    fs.scroll_to_sel = true;
}

/// Home/End — на крайние строки показанного вида. Как и [`fs_sel_move`]:
/// считаем по `view` (после сортировки/фильтра), а не по `entries`.
fn fs_sel_edge(fs: &mut FsExplorer, to_end: bool) {
    if fs.view.is_empty() {
        return;
    }
    let idx = if to_end { fs.view.len() - 1 } else { 0 };
    fs_sel_at(fs, idx);
}

/// Ставит выделение на строку `idx` показанного вида. Стрелка — это
/// навигация, а не расширение: набор схлопывается к строке, якорь едет вместе
/// с ней (в Windows стрелка тоже снимает Ctrl-выделение). Снимает метку
/// удаления и просит доскроллить строку в кадр, если она реально сменилась.
fn fs_sel_at(fs: &mut FsExplorer, idx: usize) {
    let name = fs.view[idx].name.clone();
    let changed = fs.sel.as_deref() != Some(name.as_str());
    if !changed && fs.extra.is_empty() {
        return;
    }
    if changed {
        // Смена выделения снимает метку удаления — иначе второй Delete стёр бы
        // уже другую цель (та же правило, что в `fs_row_actions`).
        fs.confirm = None;
        fs.scroll_to_sel = true;
    }
    fs.anchor = Some(name.clone());
    fs.sel = Some(name);
    fs.extra.clear();
}

// ─── Буфер обмена: Ctrl+C / Ctrl+X / Ctrl+V ─────────────────────────────────

/// Кладёт запись `name` текущего каталога в буфер окна (Ctrl+C/X, пункт ПКМ).
///
/// Путь собирается **в момент копирования** и дальше не пересчитывается:
/// вставка идёт в тот каталог, что открыт сейчас, а источник остаётся тем,
/// что видел человек (в Windows ровно так — вырезал в одном дереве, вставил
/// в другом). Корень диска не кладём: копировать его ядро запрещает, а буфер,
/// который падает при каждой вставке, хуже честного отказа уже сейчас.
fn fs_clip_set(fs: &mut FsExplorer, names: &[String], cut: bool) {
    // Только реальные каталоги (пустое имя = «Этот компьютер») и никаких корней
    // диска: копировать их ядро запрещает, а буфер, падающий при каждой вставке,
    // хуже честного отказа уже сейчас.
    let paths: Vec<String> = names
        .iter()
        .filter(|n| !n.is_empty())
        .map(|n| fs_join(&fs.path, n))
        .filter(|p| Path::new(p).parent().is_some())
        .collect();
    if paths.is_empty() {
        fs.status = String::from("Корень диска в буфер не кладём — копировать его нельзя.");
        fs.failed = false;
        return;
    }
    let skipped = names.len() - paths.len();
    fs.clip = Some(FsClip { paths, cut });
    fs.status = format!(
        "{} {} — вставьте в любой каталог (Ctrl+V).{}",
        if cut { "Вырезано" } else { "Скопировано" },
        fs_plural(names.len(), "объект", "объекта", "объектов"),
        if skipped > 0 {
            format!(" Корней диска в наборе: {} — пропущены.", skipped)
        } else {
            String::new()
        }
    );
    fs.failed = false;
}

/// Строка — тот объект, что лежит в буфере **на вырезание**: Windows гасит
/// его до самой вставки, поэтому и мы приглушаем имя и добавляем ✂ в
/// подсказку. Сравнение по полному пути и без регистра — в Windows регистр
/// путей не значим, а ядро может вернуть его в другом виде.
fn fs_is_cut(fs: &FsExplorer, name: &str) -> bool {
    let path = fs_join(&fs.path, name);
    fs.clip
        .as_ref()
        .is_some_and(|c| c.cut && c.paths.iter().any(|p| p.eq_ignore_ascii_case(&path)))
}

/// Полный путь вставки: текущий каталог + **имя** источника из буфера.
/// Чистая функция — юнит-тесты гоняют её без окна и без IPC.
///
/// Имя берётся последним компонентом пути, поэтому копия ложится рядом с
/// источником, а не внутрь него. `dir` пустым бывать не должен — на
/// «Этот компьютере» вставлять некуда, [`fs_paste`] отсекает это раньше.
fn fs_paste_dst(dir: &str, src: &str) -> String {
    let name = Path::new(src)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    fs_join(dir, &name)
}

/// Вставка: копия (`FsCopy`) либо перенос (`FsRename`) в текущий каталог.
///
/// Флаг [`FsExplorer::clip_cut_on_ok`] ставится **до** отправки и снимается в
/// [`fs_clip_settle`] по ответу: перенос гасит буфер только при успехе —
/// неудачная вставка не должна терять вырезанное. Занятая цель — ошибка со
/// словами ядра (автопереименование «имя - копия» в проводнике мы не делаем:
/// оно требовало бы нового листинга ради косметики).
fn fs_paste(fs: &mut FsExplorer) {
    let Some(clip) = fs.clip.clone() else {
        fs.status = String::from("Буфер обмена пуст — сначала Ctrl+C или Ctrl+X.");
        fs.failed = false;
        return;
    };
    if fs.busy {
        fs.status = String::from("Предыдущий запрос к ядру ещё идёт…");
        fs.failed = false;
        return;
    }
    if fs.path.is_empty() {
        fs.status = String::from("На «Этот компьютере» вставлять некуда — откройте папку.");
        fs.failed = false;
        return;
    }
    let mut reqs = Vec::new();
    let mut same_dir = 0usize;
    for src in &clip.paths {
        let dst = fs_paste_dst(&fs.path, src);
        if dst.eq_ignore_ascii_case(src) {
            // Источник уже здесь — вставлять некуда (не ошибка, а no-op, как
            // в Windows, где такой пункт в меню просто неактивен).
            same_dir += 1;
            continue;
        }
        reqs.push(if clip.cut {
            Request::FsRename {
                from: src.clone(),
                to: dst,
            }
        } else {
            Request::FsCopy {
                src: src.clone(),
                dst,
            }
        });
    }
    if reqs.is_empty() {
        fs.status = if same_dir > 0 {
            String::from("Источник уже в этом каталоге — вставлять некуда.")
        } else {
            String::from("В буфере нечего вставлять.")
        };
        fs.failed = false;
        return;
    }
    fs.clip_cut_on_ok = clip.cut;
    if !fs_spawn_batch(fs, reqs, false) {
        // Запрос не ушёл — ответа не будет вовсе, флаг висеть не должен.
        fs.clip_cut_on_ok = false;
    }
}

/// Ответ на мутацию: успех гасит буфер только у переноса, ошибка не гасит
/// ничего (см. [`fs_paste`]). Вызывается из **обеих** веток `Mutated` в
/// [`fs_apply_reply`]; для прочих мутаций — no-op, флаг там не выставлен.
fn fs_clip_settle(fs: &mut FsExplorer, ok: bool) {
    if fs.clip_cut_on_ok {
        if ok {
            fs.clip = None;
        }
        fs.clip_cut_on_ok = false;
    }
}

// ─── Оформление списка: колонки и формат ───────────────────────────────────

/// Ширина строки списка: у `LIST_W` уходит полоса прокрутки.
fn fs_row_width() -> f32 {
    LIST_W - LIST_GUTTER
}

/// Правые края колонок «Тип», «Размер» и «Изменён» внутри строки шириной `w`.
/// Шапка и строки пользуются одной функцией, иначе заголовки разъедутся.
/// Колонки идут вплотную (как в «Проводнике»): дата упирается в `w - 4`,
/// размер — в начало даты, тип — в начало размера.
fn fs_cols(w: f32) -> (f32, f32, f32) {
    let date = w - 4.0;
    let size = date - COL_DATE_W;
    let ty = size - COL_SIZE_W;
    (ty, size, date)
}

/// Сколько влезает в колонку имени: от левого края до начала «Тип» (6 px
/// воздуха между колонками, как было между именем и размером).
fn fs_name_end(w: f32) -> f32 {
    fs_cols(w).0 - COL_TYPE_W - 6.0
}

/// Свободно/всего в байтах → «14 Б» / «1.4 КБ» / «3.2 ГБ».
fn fs_bytes(b: u64) -> String {
    const K: f64 = 1024.0;
    let b = b as f64;
    if b < K {
        format!("{} Б", b as u64)
    } else if b < K * K {
        format!("{:.1} КБ", b / K)
    } else if b < K * K * K {
        format!("{:.1} МБ", b / (K * K))
    } else {
        format!("{:.1} ГБ", b / (K * K * K))
    }
}

/// Колонка «Размер». У диска это **свободное** место — на уровне «Этот
/// компьютер» у записи нет «размера», а свободно именно то, за чем смотрят.
fn fs_fmt_size(e: &FsEntry) -> String {
    if e.is_drive() && e.total > 0 {
        return fs_bytes(e.free);
    }
    if e.is_dir {
        return String::from("—");
    }
    fs_bytes(e.size)
}

/// Колонка «Изменён»: `19.10.2026 14:32`, локальное время.
///
/// У диска даты изменения нет, поэтому там — файловая система (`NTFS` …):
/// колонка пустой осталась бы, а ФС в «Проводнике» есть в свойствах тома.
fn fs_fmt_date(e: &FsEntry) -> String {
    if e.is_drive() {
        return e.fs_type.clone();
    }
    if e.mtime == 0 {
        return String::new();
    }
    chrono::DateTime::from_timestamp(e.mtime as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%d.%m.%Y %H:%M").to_string())
        .unwrap_or_default()
}

/// Колонка «Тип» — подписи как в «Проводнике»: «Папка», «TXT-файл», «Файл».
/// Диски подписываются по Win32-типу ([`FsEntry::drive_kind`]).
fn fs_fmt_type(e: &FsEntry) -> String {
    if e.is_drive() {
        return String::from(e.drive_kind());
    }
    if e.is_dir {
        return String::from("Папка");
    }
    match e.name.rsplit_once('.') {
        // Длинное «расширение» — скорее всего точка в середине имени, а не
        // тип: такое «PDF-ДОКУМЕНТ-ЕЩЁ-ЧТО-ТО» в колонку не годится.
        Some((_, ext)) if !ext.is_empty() && ext.len() <= 8 => {
            format!("{}-файл", ext.to_ascii_uppercase())
        }
        _ => String::from("Файл"),
    }
}

// ─── Четыре ряда окна ──────────────────────────────────────────────────────

/// Кнопка «создать»: имя берётся из строки ввода, запрос собирает `make`.
/// Делает одинаковыми «＋ Папка» и «＋ Файл» — они различались только подписью
/// и одним полем структуры.
fn fs_btn_create(
    ui: &mut egui::Ui,
    fs: &mut FsExplorer,
    label: &str,
    prompt: &str,
    make: fn(String) -> Request,
) {
    if ui.add_enabled(!fs.busy, egui::Button::new(label)).clicked() {
        if let Some(name) = fs_named_input(fs, prompt) {
            let path = fs_join(&fs.path, &name);
            fs_spawn(fs, make(path), FsKind::Mutating { clear_sel: false });
        }
    }
}

/// Строка пути: «←», хлебные крошки, ⟳ и подсказка справа.
fn fs_row_path(ui: &mut egui::Ui, fs: &mut FsExplorer) {
    let mut back = false;
    let mut forward = false;
    let mut up = false;
    let mut reload = false;
    let mut go: Option<String> = None;
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), ROW_H),
        egui::Layout::left_to_right(egui::Align::Min),
        |ui| {
            if ui
                .add_enabled(!fs.busy && !fs.hist.is_empty(), egui::Button::new("←"))
                .on_hover_text("Назад")
                .clicked()
            {
                back = true;
            }
            // → — возврат с «назада», гаснет при любом новом движении
            // (`hist_push` чистит стек), как в «Проводнике».
            if ui
                .add_enabled(!fs.busy && !fs.fwd.is_empty(), egui::Button::new("→"))
                .on_hover_text("Вперёд")
                .clicked()
            {
                forward = true;
            }
            // ↑ — как в «Проводнике Windows»: отдельная кнопка, а не только
            // клик по родительской крошке (та ведёт на конкретный сегмент пути).
            if ui
                .add_enabled(!fs.busy && !fs.path.is_empty(), egui::Button::new("↑"))
                .on_hover_text("Вверх")
                .clicked()
            {
                up = true;
            }
            // Крошки собираются до цикла: дальше `fs` берётся целиком, а
            // список подписок на него висеть не должен.
            let crumbs = fs_crumbs(&fs.path);
            for (i, (label, full)) in crumbs.iter().enumerate() {
                if i > 0 {
                    ui.label(
                        egui::RichText::new("›").size(11.0).color(egui::Color32::from_rgb(140, 140, 148)),
                    );
                }
                if ui.small_button(label).clicked() {
                    go = Some(full.clone());
                }
            }
            ui.add_space(8.0);
            if ui
                .add_enabled(!fs.busy, egui::Button::new("⟳"))
                .on_hover_text("Обновить список")
                .clicked()
            {
                reload = true;
            }
            // Строка адреса — как в «Проводнике»: набранный путь уходит в ядро
            // по Enter. Сверяем с `current_path()` (канонический путь без `\\?\`),
            // а не с `fs.path`: сравнивать с префиксной формой запрещено.
            // `show()` вместо `ui.add()`: нужен не только `Response`, но и
            // состояние курсора — см. ветку `focus_addr` ниже.
            let mut addr_out = egui::TextEdit::singleline(&mut fs.addr)
                .hint_text("путь — Enter")
                .desired_width(200.0)
                .show(ui);
            let addr = addr_out.response;
            // Alt+D / F4: фокус и **выделение пути целиком** — как в
            // «Проводнике», набор сразу затирает старый адрес. Прямого
            // `select_all` у `Response` в egui нет, поэтому диапазон ставим
            // в состояние TextEdit вручную (0 … длина текста) и кладём обратно
            // тем же `id`, что и сам виджет.
            if fs.focus_addr {
                addr.request_focus();
                let last = egui::text::CCursor::new(fs.addr.chars().count());
                let range =
                    egui::text::CCursorRange::two(egui::text::CCursor::new(0), last);
                addr_out.state.cursor.set_char_range(Some(range));
                addr_out.state.store(ui.ctx(), addr.id);
                fs.focus_addr = false;
            }
            if addr.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                let target = fs.addr.trim().to_string();
                if !target.is_empty() && target != fs.current_path() {
                    go = Some(target);
                }
            }
            // Поиск — клиентский фильтр списка, без IPC и без рекурсии:
            // каждый символ сразу пересобирает `view` (`fs_query_changed`).
            // Стоит справа от адреса, как «Поиск» в «Проводнике»; очистка —
            // ✕ или Escape в поле (фокус снимается, запрос возвращается).
            let search = ui.add(
                egui::TextEdit::singleline(&mut fs.query)
                    .hint_text("поиск — Ctrl+F")
                    .desired_width(140.0),
            );
            if fs.focus_search {
                search.request_focus();
                fs.focus_search = false;
            }
            let mut esc_clear = false;
            if search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                fs.query.clear();
                esc_clear = true;
            }
            let clear = !fs.query.is_empty()
                && ui
                    .small_button("✕")
                    .on_hover_text("Очистить поиск")
                    .clicked();
            if search.changed() || clear || esc_clear {
                fs_query_changed(fs);
            }
            // «Вид → Скрытые элементы» из Windows: тумблер пересобирает только
            // локальный вид — ядро и так прислало всё, фильтрация не его дело.
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let resp = ui.checkbox(&mut fs.show_hidden, egui::RichText::new("скрытые").size(11.0));
                if resp.changed() {
                    fs_query_changed(fs);
                }
            });
        },
    );
    if back {
        fs_back(fs);
    } else if forward {
        fs_forward(fs);
    } else if up {
        fs_up(fs);
    } else if reload {
        fs_reload(fs);
    } else if let Some(target) = go {
        fs_navigate(fs, &target);
    }
}

/// Строка действий: имя берётся из строки ввода, «кто» — из выделения.
fn fs_row_actions(ui: &mut egui::Ui, fs: &mut FsExplorer) {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), ROW_H),
        egui::Layout::left_to_right(egui::Align::Min),
        |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut fs.input)
                    .hint_text("имя файла или папки")
                    .desired_width(160.0),
            );
            fs_btn_create(ui, fs, "＋ Папка", "Введите имя папки.", |path| {
                Request::FsMkdir { path }
            });
            // FsCreate, а не FsWrite с пустым содержимым: тот обнулял бы файл с уже
            // занятым именем. Проверка занятости — на стороне ядра (`create_new`),
            // а не по нашему списку: тот может отставать от диска.
            fs_btn_create(ui, fs, "＋ Файл", "Введите имя файла.", |path| {
                Request::FsCreate { path }
            });
            ui.separator();
            // Вставка — единственная кнопка, которой не нужно выделение:
            // цель задаёт текущий каталог. Активна, пока в буфере есть что-то
            // (в пустом меню проводника пункт тоже пропадает).
            if ui
                .add_enabled(
                    fs.clip.is_some() && !fs.busy,
                    egui::Button::new("⎗ Вставить"),
                )
                .on_hover_text("Ctrl+V — вставить в текущий каталог")
                .clicked()
            {
                fs_paste(fs);
            }
            ui.separator();
            // Клонируем набор сразу: ниже идёт `&mut fs`, а цикл по entries
            // держал бы на него заимствование. `sel` — основная строка, она же
            // цель для одиночных действий (переименование, «Админ»).
            let sel_names = fs_sel_names(fs);
            let has_sel = !sel_names.is_empty();
            // Одиночные действия работают только с ровно одной строкой —
            // множественное переименование в «Проводнике» не было и у нас нет.
            let single = if sel_names.len() == 1 {
                Some(sel_names[0].clone())
            } else {
                None
            };
            if ui
                .add_enabled(single.is_some() && !fs.busy, egui::Button::new("→ Переименовать"))
                .clicked()
            {
                // По ссылке: имя нужно ещё ниже, в ветке «Удалить».
                if let Some(name) = &single {
                    if let Some(new_name) = fs_named_input(fs, "Введите новое имя.") {
                        let from = fs_join(&fs.path, name);
                        let to = fs_join(&fs.path, &new_name);
                        fs_spawn(
                            fs,
                            Request::FsRename { from, to },
                            FsKind::Mutating { clear_sel: true },
                        );
                    }
                }
            }
            // Удаление в два клика. Песочницы больше нет (корень — все диски),
            // поэтому один щелчок по выделенной строке мог бы унести дерево
            // целиком; первый клик только метит **весь набор** и красит
            // кнопку. Логика общая с Delete — см. `fs_delete_rows`.
            let armed = fs.confirm.clone();
            let del_label = match &armed {
                Some(c) if c == &sel_names => format!("✓ Точно {}?", fs_sel_phrase(c)),
                _ => String::from("✕ Удалить"),
            };
            if ui
                .add_enabled(has_sel && !fs.busy, egui::Button::new(del_label))
                .clicked()
            {
                fs_delete_rows(fs, &sel_names);
            }
            // Запуск от имени администратора — то же, что «ПКМ → Запуск от имени
            // администратора» в Windows: C#-мост (vlaunch runas) шлёт ShellExecute
            // с verb'ом runas, UAC-диалог системы подтверждает сам пользователь.
            // Показываем только для запускаемых расширений и только когда выделен
            // файл; ответ запроса ждёт, пока UAC не закроется.
            let exec_ext = single
                .as_deref()
                .and_then(|n| n.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()))
                .unwrap_or_default();
            let can_admin = single.is_some()
                && !fs.busy
                && ["exe", "bat", "cmd", "ps1", "py"].contains(&exec_ext.as_str());
            if ui
                .add_enabled(can_admin, egui::Button::new("▲ Админ"))
                .on_hover_text("Запуск от имени администратора (UAC)")
                .clicked()
            {
                if let Some(name) = single.clone() {
                    let path = fs_join(&fs.path, &name);
                    fs_spawn(
                        fs,
                        Request::ShellExec {
                            mode: String::from("runas"),
                            target: path,
                        },
                        FsKind::Status,
                    );
                }
            }
            // Спросить ИИ — вопрос про то, на что смотрит человек: выделенное
            // в списке, иначе текущая папка, иначе диски. Клик IPC не делает,
            // поэтому ни `busy`, ни слива ответа ему не нужно.
            if ui
                .button("» Спросить ИИ")
                .on_hover_text("Открыть панель ИИ с вопросом про выделенное.")
                .clicked()
            {
                let prefill = fs_ask_ai_prefill(fs);
                fs.ask_ai = Some(prefill);
            }
        },
    );
}

/// Вопрос для панели ИИ: про выделенное, иначе про текущую папку, иначе про
/// сам компьютер. Путь показываем «как есть» (без префикса `\\?\`) — сравнивать
/// с такой строкой запрещено, см. `fs_pretty`.
fn fs_ask_ai_prefill(fs: &FsExplorer) -> String {
    if let Some(name) = &fs.sel {
        return format!(
            "Расскажи про {}",
            fs_pretty(Path::new(&fs_join(&fs.path, name)))
        );
    }
    let here = fs.current_path();
    if here.is_empty() {
        String::from("Перечисли диски этого компьютера.")
    } else {
        format!("Что мне знать про папку {}?", here)
    }
}

/// Шапка колонок списка. Рисуется отдельно от строк и не прокручивается —
/// иначе после десятой записи было бы непонятно, где тип, а где дата.
///
/// Колонки кликабельны, как в «Проводнике»: первый клик — по возрастанию,
/// повторный — по убыванию; активная помечена стрелкой. Сортировка меняет
/// только локальный `view` ([`fs_rebuild_view`]) — ответ ядра не трогается.
fn fs_list_header(ui: &mut egui::Ui, fs: &mut FsExplorer) {
    let w = fs_row_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, HEADER_H), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, egui::Color32::from_rgb(38, 38, 44));
    let (ty_x, size_x, date_x) = fs_cols(w);
    let cy = rect.center().y;
    let font = egui::FontId::proportional(10.0);
    // Зоны клика совпадают с колонками текста в строках (`fs_cols`), имя —
    // от края до `fs_name_end` плюс 6 px воздуха до «Тип».
    let cells = [
        (
            egui::Rect::from_min_max(
                egui::pos2(rect.left(), rect.top()),
                egui::pos2(fs_name_end(w) + 6.0, rect.bottom()),
            ),
            "Имя",
            SORT_NAME,
            rect.left() + 6.0,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(ty_x - COL_TYPE_W, rect.top()),
                egui::pos2(ty_x, rect.bottom()),
            ),
            "Тип",
            SORT_TYPE,
            ty_x,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(size_x - COL_SIZE_W, rect.top()),
                egui::pos2(size_x, rect.bottom()),
            ),
            "Размер",
            SORT_SIZE,
            size_x,
        ),
        (
            egui::Rect::from_min_max(
                egui::pos2(date_x - COL_DATE_W, rect.top()),
                egui::pos2(date_x, rect.bottom()),
            ),
            "Изменён",
            SORT_DATE,
            date_x,
        ),
    ];
    let mut clicked: Option<u8> = None;
    for (r, title, col, anchor) in cells {
        let resp = ui.interact(r, ui.id().with(("fs_hdr", col)), egui::Sense::click());
        if resp.hovered() {
            ui.painter()
                .rect_filled(r, 3.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 14));
        }
        if resp.clicked() {
            clicked = Some(col);
        }
        let active = fs.sort_col == col;
        let color = if active {
            egui::Color32::from_rgb(226, 226, 234)
        } else {
            egui::Color32::from_rgb(160, 160, 168)
        };
        let text = match (active, fs.sort_desc) {
            (true, false) => format!("{} ▲", title),
            (true, true) => format!("{} ▼", title),
            _ => title.to_string(),
        };
        let align = if col == SORT_NAME {
            egui::Align2::LEFT_CENTER
        } else {
            egui::Align2::RIGHT_CENTER
        };
        let pos = if col == SORT_NAME {
            egui::pos2(r.left() + 6.0, cy)
        } else {
            egui::pos2(anchor, cy)
        };
        painter.text(pos, align, text, font.clone(), color);
    }
    if let Some(col) = clicked {
        if fs.sort_col == col {
            fs.sort_desc = !fs.sort_desc;
        } else {
            fs.sort_col = col;
            fs.sort_desc = false;
        }
        fs_rebuild_view(fs);
    }
    painter.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(60, 60, 66)),
    );
}

/// Слева список каталога, справа редактор — обе панели на одной явной высоте.
///
/// Обе обёрнуты в `with_layout(top_down)`: дочерний ui наследует раскладку
/// родителя, а родитель — горизонтальный ряд, и имена леглись бы в одну строку,
/// тянув окно на 1430 px. `max_width` не спасает: он применяется до измерения
/// контента, а при `auto_shrink[0] = false` итоговая ширина = max(доступная, контент).
fn fs_panes(ui: &mut egui::Ui, fs: &mut FsExplorer) {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), PANE_H),
        egui::Layout::left_to_right(egui::Align::Min),
        |ui| {
            fs_pane_list(ui, fs);
            ui.separator();
            fs_pane_editor(ui, fs);
        },
    );
}

/// Список записей текущего каталога: колонки «Имя / Тип / Размер / Изменён».
///
/// Рисуется не `fs.entries` (что прислало ядро), а `fs.view` — отфильтрованный
/// и отсортированный вариант; пересборка в [`fs_rebuild_view`], состояние —
/// клики по шапке и чекбокс «скрытые».
///
/// Строка — один прямоугольник, а не `selectable_label`: так колонки справа
/// выравниваются по правому краю, а не едут за длинным именем. Двойной клик
/// откладывается до конца цикла: `fs_enter`/`fs_open_file` берут
/// `&mut FsExplorer` целиком, а цикл держит на `view` заимствование.
fn fs_pane_list(ui: &mut egui::Ui, fs: &mut FsExplorer) {
    let w = fs_row_width();
    ui.allocate_ui_with_layout(
        egui::vec2(LIST_W, PANE_H),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            fs_list_header(ui, fs);
            egui::ScrollArea::vertical()
                .id_source("fs_list")
                .max_width(LIST_W)
                .max_height(PANE_H - HEADER_H)
                .auto_shrink([true, false])
                .show(ui, |ui| {
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        let mut enter: Option<String> = None;
                        let mut open: Option<String> = None;
                        // Пункты контекстного меню — их применяет цикл уже
                        // **после** строки: любое действие берёт `&mut fs`
                        // целиком, а цикл держит на `view` заимствование.
                        let mut m_rename: Option<String> = None;
                        let mut m_delete: Option<String> = None;
                        let mut m_copy: Option<String> = None;
                        let mut m_ai: Option<String> = None;
                        let mut m_props: Option<String> = None;
                        // (имя, вырезать?) — пункт работает по строке, над
                        // которой меню открылось, а не по выделению.
                        let mut m_clip: Option<(String, bool)> = None;
                        // Клик по строке откладывается до конца цикла — как и
                        // двойной клик: `fs_select` берёт `&mut fs` целиком,
                        // а цикл держит на `view` заимствование. Индекс —
                        // по позиции в **показанном** виде (сортировка решает).
                        let mut click: Option<(usize, bool, bool)> = None;
                        for (idx, e) in fs.view.iter().enumerate() {
                            let (rect, resp) = ui.allocate_exact_size(
                                egui::vec2(w, LIST_ROW_H),
                                egui::Sense::click(),
                            );
                            let selected = fs_is_selected(fs, &e.name);
                            if selected {
                                ui.painter().rect_filled(
                                    rect,
                                    3.0,
                                    egui::Color32::from_rgb(52, 74, 110),
                                );
                            } else if resp.hovered() {
                                ui.painter().rect_filled(
                                    rect,
                                    3.0,
                                    egui::Color32::from_rgba_unmultiplied(255, 255, 255, 20),
                                );
                            }
                            // Стрелка ↑/↓ перенесла выделение — строка могла
                            // уехать за край кадра: просим ScrollArea доскроллить
                            // её внутрь (только для строк: клик по видимой строке
                            // прыжка не заслуживает, поэтому флаг и сбрасывается).
                            if selected && fs.scroll_to_sel {
                                resp.scroll_to_me(Some(egui::Align::Center));
                                fs.scroll_to_sel = false;
                            }

                            // Скрытые/системные (видны, потому что человек их
                            // включил) приглушаются — как полупрозрачные иконки
                            // в «Проводнике»: видно, но не кричит. Вырезанное
                            // в буфер гасит Windows до самой вставки — тот же
                            // приём, только ещё сильнее.
                            let cut = fs_is_cut(fs, &e.name);
                            let name_color = if cut {
                                egui::Color32::from_rgb(120, 120, 132)
                            } else if e.is_secret() {
                                egui::Color32::from_rgb(140, 140, 150)
                            } else {
                                egui::Color32::from_rgb(224, 224, 230)
                            };

                            // Имя — с обрезкой по колонке: длинное имя не должен
                            // заезжать под «Тип», как и в «Проводнике».
                            let name_rect = egui::Rect::from_min_max(
                                egui::pos2(rect.left() + 4.0, rect.top()),
                                egui::pos2(fs_name_end(w), rect.bottom()),
                            );
                            let glyph = if e.is_dir { "▸" } else { "·" };
                            // У диска к `C:\` дописывается метка тома — так же
                            // «Этот компьютер» показывает «Локальный диск (С:)».
                            let mut text = format!("{} {}", glyph, e.name);
                            if e.is_drive() && !e.label.is_empty() {
                                text = format!("{} — {}", text, e.label);
                            }
                            ui.painter().with_clip_rect(name_rect).text(
                                name_rect.left_center(),
                                egui::Align2::LEFT_CENTER,
                                text,
                                egui::FontId::proportional(12.0),
                                name_color,
                            );

                            let cy = rect.center().y;
                            let (ty_x, size_x, date_x) = fs_cols(w);
                            let dim = egui::Color32::from_rgb(168, 168, 176);
                            let font = egui::FontId::proportional(10.0);
                            ui.painter().text(
                                egui::pos2(ty_x, cy),
                                egui::Align2::RIGHT_CENTER,
                                fs_fmt_type(e),
                                font.clone(),
                                dim,
                            );
                            ui.painter().text(
                                egui::pos2(size_x, cy),
                                egui::Align2::RIGHT_CENTER,
                                fs_fmt_size(e),
                                font.clone(),
                                dim,
                            );
                            ui.painter().text(
                                egui::pos2(date_x, cy),
                                egui::Align2::RIGHT_CENTER,
                                fs_fmt_date(e),
                                font,
                                dim,
                            );

                            // Полоса свободного места под именем диска — фирменный
                            // приём «Этот компьютер»: доля **свободного** места,
                            // зелёная, пока хватает, желтеет и краснеет к концу.
                            if e.is_drive() && e.total > 0 {
                                let frac = (e.free as f64 / e.total as f64).clamp(0.0, 1.0) as f32;
                                let bar = egui::Rect::from_min_max(
                                    egui::pos2(rect.left() + 4.0, rect.bottom() - 3.0),
                                    egui::pos2(fs_name_end(w) - 4.0, rect.bottom() - 1.0),
                                );
                                ui.painter()
                                    .rect_filled(bar, 1.0, egui::Color32::from_rgb(58, 58, 66));
                                let fill = egui::Rect::from_min_max(
                                    bar.min,
                                    egui::pos2(bar.left() + bar.width() * frac, bar.bottom()),
                                );
                                let color = if frac > 0.5 {
                                    egui::Color32::from_rgb(86, 175, 80)
                                } else if frac > 0.2 {
                                    egui::Color32::from_rgb(240, 190, 60)
                                } else {
                                    egui::Color32::from_rgb(230, 90, 70)
                                };
                                ui.painter().rect_filled(fill, 1.0, color);
                            }

                            // Подсказка строки — как в «Проводнике»: для диска
                            // вид + ФС + обе цифры (по колонкам им не
                            // уместиться), для обычной записи — тип, размер и
                            // дата; скрытые ещё и помечены словом.
                            let mut tip = fs_fmt_type(e);
                            if e.is_drive() {
                                if !e.fs_type.is_empty() {
                                    tip = format!("{} · {}", tip, e.fs_type);
                                }
                                if e.total > 0 {
                                    tip = format!(
                                        "{} · свободно {} из {}",
                                        tip,
                                        fs_bytes(e.free),
                                        fs_bytes(e.total),
                                    );
                                }
                            } else {
                                if !e.is_dir {
                                    tip = format!("{} · {}", tip, fs_fmt_size(e));
                                }
                                let date = fs_fmt_date(e);
                                if !date.is_empty() {
                                    tip = format!("{} · изменён {}", tip, date);
                                }
                                if e.is_secret() {
                                    tip = format!("{} · скрытый", tip);
                                }
                            }
                            if cut {
                                tip = format!("{} · вырезано (Ctrl+V вставит сюда)", tip);
                            }
                            let resp = resp.on_hover_text(tip);

                            if resp.clicked() {
                                // Ctrl/Shift читаем здесь же: к моменту
                                // применения клавиши могли отпуститься.
                                click = Some((
                                    idx,
                                    ui.input(|i| i.modifiers.ctrl),
                                    ui.input(|i| i.modifiers.shift),
                                ));
                                // Клик — по строке и так видимой; доскролла
                                // не просим, иначе список дёрнулся бы к центру.
                                fs.scroll_to_sel = false;
                            }
                            if resp.double_clicked() {
                                if e.is_dir {
                                    enter = Some(e.name.clone());
                                } else {
                                    open = Some(e.name.clone());
                                }
                            }

                            // Контекстное меню строки — как в «Проводнике».
                            // `clicked()` в egui — только левая кнопка, так что
                            // правый клик выделение не трогает: пункты работают
                            // по имени той строки, над которой меню открылось.
                            // Переименование/удаление диску не предлагаем — ядро
                            // корень диска и так не тронет, а в меню это видно
                            // как сломанная функция.
                            resp.context_menu(|ui| {
                                if ui.button("Открыть").clicked() {
                                    if e.is_dir {
                                        enter = Some(e.name.clone());
                                    } else {
                                        open = Some(e.name.clone());
                                    }
                                }
                                if !e.is_drive() && ui.button("Переименовать").clicked() {
                                    m_rename = Some(e.name.clone());
                                }
                                ui.separator();
                                // Вырезать/Копировать — как в «Проводнике»;
                                // диску не предлагаем (корень не копируется и
                                // не переносится — см. `fs_clip_set`).
                                if !e.is_drive() {
                                    if ui
                                        .button("Вырезать")
                                        .on_hover_text("Ctrl+X")
                                        .clicked()
                                    {
                                        m_clip = Some((e.name.clone(), true));
                                    }
                                    if ui
                                        .button("Копировать")
                                        .on_hover_text("Ctrl+C")
                                        .clicked()
                                    {
                                        m_clip = Some((e.name.clone(), false));
                                    }
                                    ui.separator();
                                }
                                if ui.button("Копировать путь").clicked() {
                                    m_copy = Some(e.name.clone());
                                }
                                if ui.button("Спросить ИИ").clicked() {
                                    m_ai = Some(e.name.clone());
                                }
                                if !e.is_drive() {
                                    ui.separator();
                                    if ui.button("✕ Удалить").clicked() {
                                        m_delete = Some(e.name.clone());
                                    }
                                }
                                ui.separator();
                                if ui
                                    .button("Свойства")
                                    .on_hover_text("Alt+Enter")
                                    .clicked()
                                {
                                    m_props = Some(e.name.clone());
                                }
                            });
                        }
                        // Применение клика — уже вне цикла (`fs_select`
                        // меняет `&mut fs` целиком). Метка удаления снимается,
                        // если набор изменился: второй Delete стёр бы уже
                        // другую цель.
                        if let Some((idx, ctrl, shift)) = click {
                            let names: Vec<&str> =
                                fs.view.iter().map(|e| e.name.as_str()).collect();
                            let before = fs_sel_names(fs);
                            let (sel, extra, anchor) = fs_select(
                                &names,
                                fs.sel.clone(),
                                fs.extra.clone(),
                                fs.anchor.clone(),
                                idx,
                                ctrl,
                                shift,
                            );
                            fs.sel = sel;
                            fs.extra = extra;
                            fs.anchor = anchor;
                            if fs_sel_names(fs) != before {
                                fs.confirm = None;
                            }
                        }
                        if let Some(d) = enter {
                            fs_enter(fs, &d);
                        }
                        if let Some(f) = open {
                            // Текст остаётся во встроенном редакторе — он же для
                            // него и просмотрщик; всё остальное (картинки, PDF,
                            // архивы) уходит системе, как двойной клик в «Проводнике».
                            if fs_text_ext(&f) {
                                fs_open_file(fs, &f);
                            } else {
                                fs_launch_external(fs, &f);
                            }
                        }
                        // Пункты контекстного меню — здесь же, после цикла.
                        if let Some(name) = m_rename {
                            // Строка вне набора — набор схлопывается к ней
                            // (иначе F2/переименование работали бы по чужой
                            // основной строке — см. `fs_focus_row`).
                            fs_focus_row(fs, &name);
                            fs.input = name.clone();
                            fs.status = format!(
                                "Новое имя для «{}» — в строке ввода, затем «→ Переименовать».",
                                name
                            );
                            fs.failed = false;
                        }
                        if let Some(name) = m_delete {
                            // ПКМ-удаление ставит набор на строку, над которой
                            // меню открылось, и сразу метит её: подтвердит уже
                            // сама кнопка или второй Delete — `fs_delete_rows`.
                            fs_focus_row(fs, &name);
                            fs_delete_rows(fs, &fs_sel_names(fs));
                        }
                        if let Some(name) = m_copy {
                            let path = fs_join(&fs.path, &name);
                            // Буфер обмена — через `PlatformOutput`: egui отдаст
                            // его системе после кадра, вставлять нечем.
                            ui.ctx().output_mut(|o| o.copied_text = path.clone());
                            fs.status = format!("Путь скопирован: {}", path);
                            fs.failed = false;
                        }
                        if let Some(name) = m_ai {
                            let full = fs_pretty(Path::new(&fs_join(&fs.path, &name)));
                            fs.ask_ai = Some(format!("Расскажи про {}", full));
                        }
                        if let Some(name) = m_props {
                            // ПКМ по чужой строке сначала ставит набор на неё
                            // (та же дисциплина, что у удаления/буфера), дальше
                            // — одиночный либо сводный диалог по набору.
                            fs_focus_row(fs, &name);
                            fs_props_open_sel(fs);
                        }
                        if let Some((name, cut)) = m_clip {
                            // Правый клик выделение не меняет — но буфер берётся
                            // из набора, поэтому строка, над которой меню
                            // открылось, сначала становится выделенной (уже в
                            // наборе? набор сохраняется — вырезать можно и всё).
                            fs_focus_row(fs, &name);
                            let names = fs_sel_names(fs);
                            fs_clip_set(fs, &names, cut);
                        }

                        // Пустое место списка — «Проводник» и тут говорит:
                        // левый клик снимает выделение, правый открывает меню
                        // без пункта объекта. Прямоугольник — остаток панели,
                        // минимум одна строка: когда записей больше, чем
                        // влезает, это хвостовая пустая строка в конце
                        // прокрутки (без неё список обрывался бы ровно на
                        // последней записи).
                        let fill_h =
                            (PANE_H - HEADER_H - LIST_ROW_H * fs.view.len() as f32).max(LIST_ROW_H);
                        let (_, fill) =
                            ui.allocate_exact_size(egui::vec2(w, fill_h), egui::Sense::click());
                        if fill.clicked() {
                            // Смена выделения снимает метку удаления — та же
                            // правило, что и в строках списка (и весь набор
                            // сразу, включая якорь).
                            fs_clear_sel(fs);
                        }
                        let mut e_refresh = false;
                        let mut e_up = false;
                        let mut e_rebuild = false;
                        let mut e_new = false;
                        let mut e_paste = false;
                        fill.context_menu(|ui| {
                            // «Создать папку» только внутри каталога: на
                            // «Этот компьютере» создавать нечего (как в
                            // Windows — там пункт просто отсутствует).
                            if !fs.path.is_empty() && ui.button("＋ Папка").clicked() {
                                e_new = true;
                            }
                            // «Вставить» — только когда в буфере что-то есть:
                            // пустой пункт в меню проводника тоже отсутствует.
                            if fs.clip.is_some()
                                && ui.button("Вставить").on_hover_text("Ctrl+V").clicked()
                            {
                                e_paste = true;
                            }
                            if ui.button("⟳ Обновить").clicked() {
                                e_refresh = true;
                            }
                            if ui.button("↑ Вверх").clicked() {
                                e_up = true;
                            }
                            ui.separator();
                            if ui
                                .checkbox(
                                    &mut fs.show_hidden,
                                    egui::RichText::new("Скрытые элементы").size(11.0),
                                )
                                .changed()
                            {
                                e_rebuild = true;
                            }
                        });
                        if e_refresh {
                            fs_reload(fs);
                        } else if e_up {
                            fs_up(fs);
                        } else if e_new {
                            // Общий путь создания — кнопка, меню и Ctrl+Shift+N.
                            fs_new_folder(fs);
                        } else if e_paste {
                            fs_paste(fs);
                        } else if e_rebuild {
                            fs_rebuild_view(fs);
                            let status = fs_counts(fs);
                            fs.status = status;
                            fs.failed = false;
                        }
                    });
                });
        },
    );
}

/// Редактор: заголовок файла с меткой правок, кнопка SAVE и многострочное поле.
fn fs_pane_editor(ui: &mut egui::Ui, fs: &mut FsExplorer) {
    // vertical(): длинные строки переносятся, а не скроллятся вбок — та же схема,
    // что у терминала, которая доказанно держит своё окно в 600 px. auto_shrink
    // по X выключен, чтобы редактор занимал весь остаток ряда, а не сжимался.
    egui::ScrollArea::vertical()
        .id_source("fs_code")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.horizontal(|ui| {
                    let (title, color) = if fs.file.is_empty() {
                        (
                            String::from("— файл не открыт —"),
                            egui::Color32::from_rgb(130, 130, 135),
                        )
                    } else if fs.dirty {
                        (format!("● {} *", fs.file), egui::Color32::from_rgb(255, 170, 60))
                    } else {
                        (
                            fs.file.clone(),
                            egui::Color32::from_rgb(130, 130, 135),
                        )
                    };
                    ui.colored_label(color, title);
                    if ui
                        .add_enabled(!fs.busy && !fs.file.is_empty(), egui::Button::new("SAVE"))
                        .clicked()
                    {
                        fs_save(fs);
                    }
                });
                // desired_rows — минимум высоты: без него окно схлопывалось бы до
                // пары строк, когда в каталоге два файла, и редактором было бы
                // нечем пользоваться.
                let editor = ui.add(
                    egui::TextEdit::multiline(&mut fs.code)
                        .code_editor()
                        .desired_rows(14)
                        .desired_width(f32::INFINITY),
                );
                if editor.changed() {
                    fs.dirty = true;
                }
            });
        });
}

/// Строка статуса: зелёный на успехе, красный на ошибку ядра, ⏳ пока в полёте.
/// Справа — подсказки, которые раньше занимали место в строке пути: теперь там
/// адресная строка, а горизонтали у статуса хватает даже на две подписи.
fn fs_row_status(ui: &mut egui::Ui, fs: &mut FsExplorer) {
    ui.separator();
    ui.horizontal(|ui| {
        let color = if fs.failed {
            egui::Color32::from_rgb(255, 96, 96)
        } else {
            egui::Color32::from_rgb(0, 220, 90)
        };
        let mut text = if fs.busy {
            format!("⏳ {}", fs.status)
        } else {
            fs.status.clone()
        };
        // Выделение добавляется **живьём**, а не в момент клика: статус хранит
        // последнее событие ядра, а строка «что выбрано» должна меняться от
        // одного щелчка. Во время полёта и ошибки не прибавляем — там важнее
        // сам запрос/причина сбоя.
        if !fs.busy && !fs.failed {
            if let Some(info) = fs_sel_info(fs) {
                text = format!("{} · выбрано {}", text, info);
            }
        }
        ui.colored_label(color, text);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // Кегль 10, а не дефолтный: слева теперь живёт ещё и «выбрано …»,
            // и на 940 px обе подписи обязаны уместиться без наезда.
            ui.label(
                egui::RichText::new(
                    "двойной клик — открыть · ПКМ — меню · F5 обновить · F2 имя · Del удалить · Enter — перейти",
                )
                .size(10.0)
                .color(egui::Color32::from_rgb(130, 130, 135)),
            );
        });
    });
}

// ─── Окно «Свойства» ────────────────────────────────────────────────────────

/// Снимок для окна «Свойства»: один объект либо **весь набор** выделения.
/// Снимок делается на момент открытия — диалог не перечитывается при
/// обновлении каталога, как в Windows: открытые свойства переживают F5 и
/// закрываются своим крестиком.
enum FsProps {
    /// Одиночный объект: полный путь (уже без `\\?\`, `fs_pretty` при
    /// открытии) и клон строки списка — дальше с `view` диалог не сверяется.
    One { path: String, entry: FsEntry },
    /// Несколько объектов: клонированные записи набора и каталог, в котором
    /// набор был выделен (пусто на «Этот компьютере» — строка Location не
    /// показывается).
    Group {
        location: String,
        entries: Vec<FsEntry>,
    },
}

/// Открывает «Свойства» строки `name`. Имя ищется в **показанном** списке —
/// пункты меню ведут только туда; неизвестное имя игнорируется (строка могла
/// уйти под фильтр между кликом и применением).
fn fs_props_open(fs: &mut FsExplorer, name: &str) {
    let Some(e) = fs.view.iter().find(|e| e.name == name) else {
        return;
    };
    let full = fs_pretty(Path::new(&fs_join(&fs.path, name)));
    let entry = e.clone();
    fs.props = Some(FsProps::One { path: full, entry });
}

/// Alt+Enter — «Свойства» **всего набора**, как в «Проводнике»: одна строка —
/// прежний одиночный диалог, несколько — сводный («12 объектов»: сколько
/// папок, файлов и их суммарный размер). Пустое выделение ничего не делает
/// (и открытый ранее диалог не трогает). Чистая по сокету: ни один путь не
/// доходит до `fs_spawn`.
fn fs_props_open_sel(fs: &mut FsExplorer) {
    let names = fs_sel_names(fs);
    match names.len() {
        0 => {}
        1 => fs_props_open(fs, &names[0]),
        _ => {
            let entries: Vec<FsEntry> = names
                .iter()
                .filter_map(|n| fs.view.iter().find(|e| &e.name == n))
                .cloned()
                .collect();
            if entries.is_empty() {
                return;
            }
            let location = fs.path.clone();
            fs.props = Some(FsProps::Group {
                location,
                entries,
            });
        }
    }
}

/// Строки сводных свойств набора: `(подпись, значение)`. Чистая функция —
/// как и [`fs_props_rows`], гоняется юнит-тестами без окна и без IPC.
///
/// Размер считается **только по файлам**: у папок он у нас не вычисляется
/// вовсе (то же правило, что у одиночных свойств), поэтому в наборе из одних
/// папок строки размера нет — отсутствие честнее «0 Б».
fn fs_props_group_rows(entries: &[FsEntry], location: &str) -> Vec<(String, String)> {
    let total = entries.len();
    let folders = entries.iter().filter(|e| e.is_dir).count();
    let files = total - folders;
    let bytes: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();

    let mut rows = vec![
        (
            String::from("Объектов"),
            format!(
                "{} {}",
                total,
                fs_plural(total, "объект", "объекта", "объектов")
            ),
        ),
        (String::from("Папок"), folders.to_string()),
        (String::from("Файлов"), files.to_string()),
    ];
    if files > 0 {
        rows.push((
            String::from("Суммарный размер"),
            format!("{} ({} байт)", fs_bytes(bytes), bytes),
        ));
    }
    if !location.is_empty() {
        rows.push((String::from("Расположение"), location.to_string()));
    }
    rows
}

/// Строки диалога свойств: `(подпись, значение)`. Чистая функция — гоняется
/// юнит-тестами без окна и без IPC; рисует их [`fs_props_window`].
///
/// Файлу/папке — тип, расположение, полный путь, размер (только файлу: размер
/// папки у нас не считается, а врать «0 Б» хуже отсутствия строки), дата и
/// атрибуты. Диску — вид, метка, ФС и три цифры объёма, как в свойствах тома
/// Windows; проценты считаются от `total`, `total == 0` вовсе не показывает
/// блок (старый ядро могло не прислать цифры).
fn fs_props_rows(path: &str, e: &FsEntry) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = Vec::new();
    if e.is_drive() {
        rows.push((String::from("Тип"), String::from(e.drive_kind())));
        rows.push((
            String::from("Метка тома"),
            if e.label.is_empty() {
                String::from("—")
            } else {
                e.label.clone()
            },
        ));
        rows.push((
            String::from("Файловая система"),
            if e.fs_type.is_empty() {
                String::from("—")
            } else {
                e.fs_type.clone()
            },
        ));
        if e.total > 0 {
            rows.push((String::from("Общий объём"), fs_bytes(e.total)));
            rows.push((
                String::from("Занято"),
                fs_bytes(e.total.saturating_sub(e.free)),
            ));
            let pct = (e.free as f64 / e.total as f64 * 100.0).round() as u64;
            rows.push((
                String::from("Свободно"),
                format!("{} ({} %)", fs_bytes(e.free), pct),
            ));
        }
        rows.push((String::from("Путь"), path.to_string()));
        return rows;
    }

    rows.push((String::from("Тип"), fs_fmt_type(e)));
    if let Some(parent) = fs_parent(path) {
        if !parent.is_empty() {
            rows.push((String::from("Расположение"), parent));
        }
    }
    rows.push((String::from("Полный путь"), path.to_string()));
    if !e.is_dir {
        rows.push((
            String::from("Размер"),
            format!("{} ({} байт)", fs_bytes(e.size), e.size),
        ));
    }
    let date = fs_fmt_date(e);
    rows.push((
        String::from("Изменён"),
        if date.is_empty() {
            String::from("—")
        } else {
            date
        },
    ));
    let mut flags: Vec<&str> = Vec::new();
    if e.attrs & FS_ATTR_HIDDEN != 0 {
        flags.push("скрытый");
    }
    if e.attrs & FS_ATTR_SYSTEM != 0 {
        flags.push("системный");
    }
    rows.push((
        String::from("Атрибуты"),
        if flags.is_empty() {
            String::from("обычный")
        } else {
            flags.join(", ")
        },
    ));
    rows
}

/// Окно «Свойства»: свой `egui::Window`, а не строка внутри «Файлов» — как в
/// Windows, диалог отдельный и крестиком закрывается именно он (`open` связан
/// с `fs.props`). Идентификатор **один** на все объекты, иначе позиция окна
/// прыгала бы к дефолтной при каждом новом объекте (id строится от заголовка,
/// а заголовок у нас содержит имя файла).
///
/// Вызывается из `draw_fs_window` после самого окна списка; при `None`
/// возвращается мгновенно — пустого окна «в холостую» каждый кадр нет.
fn fs_props_window(ctx: &egui::Context, fs: &mut FsExplorer) {
    let Some(props) = fs.props.as_ref() else {
        return;
    };
    // Всё, что нужно кадру, вычисляется до `show`: замыкание рисует только
    // готовые строки, а последующая запись `fs.props = None` требует, чтобы
    // заимствование к `fs` уже кончилось.
    let (title, rows, bar) = match props {
        FsProps::One { path, entry } => (
            format!("Свойства: {}", entry.name),
            fs_props_rows(path, entry),
            if entry.is_drive() && entry.total > 0 {
                Some((entry.free, entry.total))
            } else {
                None
            },
        ),
        FsProps::Group {
            location,
            entries,
        } => (
            format!(
                "Свойства: {} {}",
                entries.len(),
                fs_plural(entries.len(), "объект", "объекта", "объектов")
            ),
            fs_props_group_rows(entries, location),
            None,
        ),
    };
    let mut open = true;
    egui::Window::new(title)
        .id(egui::Id::new("fs_props_window"))
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .default_width(360.0)
        .show(ctx, |ui| {
            egui::Grid::new("fs_props_grid")
                .num_columns(2)
                .spacing([16.0, 4.0])
                .show(ui, |ui| {
                    let dim = egui::Color32::from_rgb(130, 130, 135);
                    for (k, v) in &rows {
                        ui.label(egui::RichText::new(k).size(11.0).color(dim));
                        ui.label(egui::RichText::new(v).size(11.0));
                        ui.end_row();
                    }
                });
            // Полоса свободного места диска — тот же приём, что в строке
            // списка, только крупнее: в свойствах тома Windows цифры всегда
            // идут вместе с визуальной долей. У сводного набора полосы нет.
            if let Some((free, total)) = bar {
                let frac = (free as f64 / total as f64).clamp(0.0, 1.0) as f32;
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 10.0),
                    egui::Sense::hover(),
                );
                ui.painter().rect_filled(rect, 2.0, egui::Color32::from_rgb(58, 58, 66));
                let fill = egui::Rect::from_min_max(
                    rect.min,
                    egui::pos2(rect.left() + rect.width() * frac, rect.bottom()),
                );
                let color = if frac > 0.5 {
                    egui::Color32::from_rgb(86, 175, 80)
                } else if frac > 0.2 {
                    egui::Color32::from_rgb(240, 190, 60)
                } else {
                    egui::Color32::from_rgb(230, 90, 70)
                };
                ui.painter().rect_filled(fill, 2.0, color);
            }
        });
    if !open {
        fs.props = None;
    }
}

impl VanguardOSApp {
    /// Разбирает ответы фоновых запросов «Файлов». Вызывается из `update()`
    /// **каждый кадр и без условий** — та же дисциплина, что у `check_ai_stream`:
    /// иначе результат зависнет в канале до следующего открытия окна, а
    /// `bg_tasks` не упадёт и egui не перестанет просить перерисовку.
    pub(super) fn fs_drain(&mut self) {
        let rx = match self.fs.pending.take() {
            Some(rx) => rx,
            None => return,
        };
        let reply = match rx.try_recv() {
            Ok(reply) => reply,
            Err(TryRecvError::Empty) => {
                // Ещё в полёте — возвращаем приёмник на место.
                self.fs.pending = Some(rx);
                return;
            }
            Err(TryRecvError::Disconnected) => {
                fs_finish(&mut self.fs);
                fs_fail(&mut self.fs, String::from("Фоновый запрос оборвался."));
                return;
            }
        };
        // Снимаем счётчик ДО применения ответа: применение может запустить
        // следующий запрос, который снова его поднимет.
        fs_finish(&mut self.fs);
        fs_apply_reply(&mut self.fs, reply);
    }

    /// Окно «Файлы»: список перечитывается у ядро по клику, а не каждый кадр —
    /// иначе на каждую рамку уходил бы IPC-вызов.
    pub(super) fn draw_fs_window(&mut self, ctx: &egui::Context) {
        // «Свойства» рисуется **до** проверки `is_open`: диалог, как в Windows,
        // переживает закрытие списка и закрывается своим крестиком. Ключи и
        // строки списка, наоборот, требуют открытого окна — ниже.
        fs_props_window(ctx, &mut self.fs);
        if !self.windows.explorer.is_open {
            // Окно закрыто — сбрасываем флаг: при следующем открытии список
            // должен перечитаться у ядра, файлы могли измениться извне.
            self.fs.loaded = false;
            return;
        }
        if !self.fs.loaded {
            // Первое открытие: список ещё пуст — просим ядро. `loaded` ставим
            // только если запрос реально ушёл, иначе при занятом полёте окно
            // навсегда решило бы, что список уже есть.
            self.fs.loaded = fs_reload_result(&mut self.fs);
        }

        self.windows.explorer.show(ctx, |ui| {
            // Клавиши — **до** отрисовки рядов: `consume_key` убирает событие из
            // очереди раньше, чем его увидит TextEdit адресной строки (тот же
            // приём, что в `document_keys`). Прямо здесь, пока `ui` цел: функции
            // нужен прямоугольник окна, а он известен до первой строки.
            let win_rect = ui.max_rect();
            fs_keys(ctx, &mut self.fs, win_rect);
            // Каждый ряд ниже — свободная функция, заимствующая только `self.fs`:
            // замыкание не дотягивается до `self` целиком, иначе оно пересеклось бы
            // с уже взятым `self.windows.explorer` (см. шапку модуля).
            fs_row_path(ui, &mut self.fs);
            fs_row_actions(ui, &mut self.fs);
            ui.separator();
            fs_panes(ui, &mut self.fs);
            fs_row_status(ui, &mut self.fs);
        });

        // Кнопка «Спросить ИИ» не могла звать панель сама: у замыкания окна
        // захвачено только `self.fs`, а панели нужно всё приложение. Флаг
        // забираем здесь же, сразу после отрисовки.
        if let Some(prefill) = self.fs.ask_ai.take() {
            self.open_ai_panel(prefill);
        }
    }
}

/// Первое открытие окна: запрос списка текущего каталога. Отдельная обёртка
/// нужна, чтобы вернуть `bool` от [`fs_reload`] — см. `loaded` выше.
fn fs_reload_result(fs: &mut FsExplorer) -> bool {
    let path = fs.path.clone();
    fs_spawn(fs, Request::FsList { path }, FsKind::Listing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanguard_os_lib::ipc::{FsListing, FS_ATTR_HIDDEN, FS_ATTR_SYSTEM};

    /// Запись-конструктор: тестам важны имя, флаги и ключи сортировки.
    fn e(name: &str, is_dir: bool, size: u64, mtime: u64, attrs: u32) -> FsEntry {
        FsEntry {
            name: String::from(name),
            is_dir,
            size,
            mtime,
            attrs,
            ..FsEntry::default()
        }
    }

    /// Имена в порядке вида — чтобы сравнивать список строк, а не структуры.
    fn names(v: &[FsEntry]) -> Vec<&str> {
        v.iter().map(|x| x.name.as_str()).collect()
    }

    /// Фильтр «скрытые» обязан прятать и HIDDEN, и SYSTEM (так делает Windows),
    /// но **считать** спрятанное — всегда, иначе статусная строка соврала бы,
    /// что объектов ровно столько, сколько видно.
    #[test]
    fn view_filters_secrets_and_counts_them() {
        let list = vec![
            e("a.txt", false, 1, 0, 0),
            e("desktop.ini", false, 2, 0, FS_ATTR_HIDDEN),
            e("SYSTEM", true, 0, 0, FS_ATTR_SYSTEM),
        ];
        let (view, hidden) = fs_build_view(&list, false, SORT_NAME, false, "");
        assert_eq!(hidden, 2);
        assert_eq!(view.len(), 1);
        assert_eq!(view[0].name, "a.txt");

        let (view, hidden) = fs_build_view(&list, true, SORT_NAME, false, "");
        assert_eq!(view.len(), 3, "включённый фильтр показывает всё");
        assert_eq!(hidden, 2, "счётчик спрятанного не зависит от фильтра");
    }

    /// Директории первыми **при любой** колонке и направлении: переворот
    /// по убыванию меняет порядок внутри группы, но не кидает файлы наверх.
    #[test]
    fn view_keeps_dirs_first_when_sorted_by_size_desc() {
        let list = vec![
            e("big.txt", false, 999, 0, 0),
            e("empty_dir", true, 0, 0, 0),
            e("mid.txt", false, 50, 0, 0),
        ];
        let (view, _) = fs_build_view(&list, false, SORT_SIZE, true, "");
        let names: Vec<&str> = view.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, vec!["empty_dir", "big.txt", "mid.txt"]);
    }

    #[test]
    fn view_sorts_by_size_and_date() {
        let list = vec![
            e("a", false, 5, 100, 0),
            e("b", false, 9, 300, 0),
            e("c", false, 7, 200, 0),
        ];
        let (by_size, _) = fs_build_view(&list, false, SORT_SIZE, false, "");
        assert_eq!(names(&by_size), vec!["a", "c", "b"]);
        let (by_date, _) = fs_build_view(&list, false, SORT_DATE, true, "");
        assert_eq!(names(&by_date), vec!["b", "c", "a"]);
    }

    /// Имя сравнивается без регистра (как у ядра), а `desc` переворачивает
    /// только порядок внутри групп — см. [`fs_build_view`].
    #[test]
    fn view_sorts_names_case_insensitive() {
        let list = vec![e("B.txt", false, 1, 0, 0), e("a.txt", false, 2, 0, 0)];
        let (asc, _) = fs_build_view(&list, false, SORT_NAME, false, "");
        assert_eq!(names(&asc), vec!["a.txt", "B.txt"]);
        let (desc, _) = fs_build_view(&list, false, SORT_NAME, true, "");
        assert_eq!(names(&desc), vec!["B.txt", "a.txt"]);
    }

    /// Пустой каталог после фильтра — не ошибка и не пустой `hidden`.
    #[test]
    fn view_handles_empty_and_all_hidden() {
        let (view, hidden) = fs_build_view(&[], false, SORT_NAME, false, "");
        assert!(view.is_empty());
        assert_eq!(hidden, 0);

        let only_secret = vec![e("desktop.ini", false, 1, 0, FS_ATTR_HIDDEN)];
        let (view, hidden) = fs_build_view(&only_secret, false, SORT_NAME, false, "");
        assert!(view.is_empty());
        assert_eq!(hidden, 1);
    }

    /// Стрелки ходят по показанному **виду** (после сортировки и фильтра),
    /// клампятся на краях, а без выделения встают на крайний элемент.
    #[test]
    fn arrows_move_selection_over_the_view() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.entries = vec![
            e("a", false, 0, 0, 0),
            e("b", false, 0, 0, 0),
            e("c", false, 0, 0, 0),
        ];
        fs_rebuild_view(&mut fs);

        fs_sel_move(&mut fs, 1);
        assert_eq!(fs.sel.as_deref(), Some("a"), "без выделения — на первый элемент");
        assert!(fs.scroll_to_sel, "новая строка должна доскроллиться в кадр");
        fs_sel_move(&mut fs, 1);
        assert_eq!(fs.sel.as_deref(), Some("b"));
        fs.scroll_to_sel = false;
        fs_sel_move(&mut fs, -1);
        assert_eq!(fs.sel.as_deref(), Some("a"));
        fs_sel_move(&mut fs, -1);
        assert_eq!(fs.sel.as_deref(), Some("a"), "упёрлись в начало");
        fs_sel_move(&mut fs, 1);
        fs_sel_move(&mut fs, 1);
        fs_sel_move(&mut fs, 1);
        assert_eq!(fs.sel.as_deref(), Some("c"), "упёрлись в конец");
    }

    /// Delete — две ступени (песочницы нет): первый только метит цель, и
    /// смена выделения метку снимает — иначе второй Delete стёр бы уже
    /// другую строку. Второй шаг здесь **не** гоняется намеренно: он уходит
    /// `fs_spawn`'ом в ядро, а юнит-тест не должен стучаться по сокету.
    #[test]
    fn delete_key_needs_two_presses_and_disarms_on_move() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.entries = vec![e("victim.txt", false, 1, 0, 0), e("other.txt", false, 2, 0, 0)];
        fs_rebuild_view(&mut fs);
        fs.sel = Some(String::from("victim.txt"));
        let names = fs_sel_names(&fs);

        fs_delete_rows(&mut fs, &names);
        assert_eq!(
            fs.confirm,
            Some(vec![String::from("victim.txt")]),
            "первый Delete только метит"
        );
        assert!(fs.pending.is_none(), "и ничего не отправляет");

        // Вид отсортирован по имени: other(0) < victim(1), значит назад.
        fs_sel_move(&mut fs, -1);
        assert_eq!(fs.sel.as_deref(), Some("other.txt"));
        assert!(fs.confirm.is_none(), "смена выделения снимает метку");
    }

    /// Стеки «назад/вперёд»: ← кладёт текущий путь в `fwd`, → возвращает его
    /// в историю, любое новое движение `fwd` стирает — как в Windows.
    /// Чистая логика ([`hist_back`] и соседи), поэтому тесту не нужен сокет.
    #[test]
    fn history_back_forward_round_trip() {
        let mut hist = vec![String::from("A"), String::from("B")];
        let mut fwd: Vec<String> = Vec::new();

        // Назад из C: цель — B, а C запоминается для →.
        assert_eq!(hist_back(&mut hist, &mut fwd, "C").as_deref(), Some("B"));
        assert_eq!(hist, vec!["A"]);
        assert_eq!(fwd, vec!["C"]);

        // Вперёд: снова в C, и ← теперь ведёт обратно на B.
        assert_eq!(hist_forward(&mut hist, &mut fwd, "B").as_deref(), Some("C"));
        assert_eq!(hist, vec!["A", "B"]);
        assert!(fwd.is_empty());

        // Новое движение гасит →: после перехода в D возвращаться некуда.
        fwd.push(String::from("X"));
        hist_push(&mut hist, &mut fwd, "D");
        assert_eq!(hist, vec!["A", "B", "D"]);
        assert!(fwd.is_empty());

        // Пустые стеки — «нет перехода», а не паника.
        let mut h = Vec::new();
        let mut f = Vec::new();
        assert!(hist_back(&mut h, &mut f, "Z").is_none());
        assert!(hist_forward(&mut h, &mut f, "Z").is_none());
    }

    /// История ограничена [`HIST_MAX`]: старые шаги выпадают, новые копятся.
    #[test]
    fn history_is_capped() {
        let mut hist = Vec::new();
        let mut fwd = Vec::new();
        for i in 0..(HIST_MAX + 5) {
            hist_push(&mut hist, &mut fwd, &format!("p{}", i));
        }
        assert_eq!(hist.len(), HIST_MAX);
        assert_eq!(hist[0], "p5", "выпали самые старые, остались последние");
        assert_eq!(hist.last().unwrap(), &format!("p{}", HIST_MAX + 4));
    }

    /// Информация о выделении для статусной строки: файл — размер, папка —
    /// «папка», диск — вид + свободно/всего; нет выделения или его уже нет в
    /// показанном списке — `None`, статус не врёт.
    #[test]
    fn sel_info_describes_file_dir_and_drive() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        let drive = FsEntry {
            name: String::from("C:\\"),
            is_dir: true,
            free: 1024 * 1024,
            total: 4 * 1024 * 1024,
            ..FsEntry::default()
        };
        fs.entries = vec![e("a.txt", false, 42, 0, 0), e("src", true, 0, 0, 0), drive];
        fs_rebuild_view(&mut fs);

        assert!(fs_sel_info(&fs).is_none(), "без выделения — ничего");

        fs.sel = Some(String::from("a.txt"));
        assert_eq!(fs_sel_info(&fs).as_deref(), Some("«a.txt» — 42 Б"));

        fs.sel = Some(String::from("src"));
        assert_eq!(fs_sel_info(&fs).as_deref(), Some("«src» — папка"));

        fs.sel = Some(String::from("C:\\"));
        let info = fs_sel_info(&fs).expect("диск в списке есть");
        assert!(info.contains("свободно 1.0 МБ из 4.0 МБ"), "got: {}", info);

        fs.sel = Some(String::from("нет_такого"));
        assert!(fs_sel_info(&fs).is_none(), "чужое имя не выдаём за выделение");
    }

    /// Семантика кликов «Проводника» целиком — чистая функция [`fs_select`]:
    /// обычный клик схлопывает, Ctrl переключает, Shift тянет диапазон.
    #[test]
    fn select_plain_ctrl_shift_click() {
        let names = ["a", "b", "c", "d"];

        // Обычный клик: набор схлопывается к строке, якорь = она же.
        let (sel, extra, anchor) = fs_select(&names, None, Vec::new(), None, 2, false, false);
        assert_eq!(sel.as_deref(), Some("c"));
        assert!(extra.is_empty());
        assert_eq!(anchor.as_deref(), Some("c"));

        // Ctrl по новой строке: добавляет, кликнутая становится основной,
        // прежняя основная уходит в набор.
        let (sel, extra, anchor) =
            fs_select(&names, Some("c".into()), Vec::new(), Some("c".into()), 0, true, false);
        assert_eq!(sel.as_deref(), Some("a"), "кликнутая — основная");
        assert_eq!(extra, vec!["c".to_string()]);
        assert_eq!(anchor.as_deref(), Some("a"), "Ctrl меняет якорь");

        // Ctrl по уже основной: снимает, место занимает последняя добавленная.
        let (sel, extra, _) =
            fs_select(&names, Some("a".into()), vec!["c".into(), "b".into()], Some("a".into()), 0, true, false);
        assert_eq!(sel.as_deref(), Some("b"));
        assert_eq!(extra, vec!["c".to_string()]);

        // Ctrl по неосновной из набора: просто снимает её, основная та же.
        let (sel, extra, _) =
            fs_select(&names, Some("a".into()), vec!["c".into()], Some("a".into()), 2, true, false);
        assert_eq!(sel.as_deref(), Some("a"));
        assert!(extra.is_empty());

        // Shift: диапазон от якоря до кликнутой, якорь не меняется.
        let (sel, extra, anchor) =
            fs_select(&names, Some("b".into()), Vec::new(), Some("b".into()), 3, false, true);
        assert_eq!(sel.as_deref(), Some("d"), "кликнутая — основная");
        assert_eq!(extra, vec!["b".to_string(), "c".to_string()]);
        assert_eq!(anchor.as_deref(), Some("b"));

        // Shift назад (клик левее якоря) — тот же диапазон в обратную
        // сторону: якорь b, клик по a → [a, b], вырезаем кликнутую.
        let (sel, extra, _) =
            fs_select(&names, Some("b".into()), Vec::new(), Some("b".into()), 0, false, true);
        assert_eq!(sel.as_deref(), Some("a"));
        assert_eq!(extra, vec!["b".to_string()]);

        // Shift без якоря — как обычный клик.
        let (sel, extra, anchor) = fs_select(&names, None, Vec::new(), None, 1, false, true);
        assert_eq!(sel.as_deref(), Some("b"));
        assert!(extra.is_empty());
        assert_eq!(anchor.as_deref(), Some("b"));

        // Клик за пределами списка — ничего не меняем (гонка с перерисовкой).
        let (sel, extra, anchor) =
            fs_select(&names, Some("a".into()), vec!["c".into()], Some("a".into()), 9, false, false);
        assert_eq!(sel.as_deref(), Some("a"));
        assert_eq!(extra, vec!["c".to_string()]);
        assert_eq!(anchor.as_deref(), Some("a"));
    }

    /// Чистка выделения при пересборке вида: невидимые строки выпадают из
    /// набора и якоря, инвариант «набор пуст ⇔ sel = None» держится, а метка
    /// удаления снимается, когда набор изменился.
    #[test]
    fn prune_sel_keeps_the_set_invariant() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.entries = vec![e("a", false, 1, 0, 0), e("b", false, 2, 0, 0), e("c", false, 3, 0, 0)];
        fs_rebuild_view(&mut fs);
        fs.sel = Some(String::from("a"));
        fs.extra = vec![String::from("b"), String::from("gone")];
        fs.anchor = Some(String::from("gone"));
        fs.confirm = Some(vec![String::from("a"), String::from("b"), String::from("gone")]);

        fs_prune_sel(&mut fs);
        assert!(fs.anchor.is_none(), "якорь-призрак выпал из вида");
        assert_eq!(fs.sel.as_deref(), Some("a"));
        assert_eq!(fs.extra, vec![String::from("b")]);
        assert!(
            fs.confirm.is_none(),
            "набор уменьшился — метка удаления не должна врать"
        );

        // Основная строка ушла, а `extra` остался: инвариант восстанавливается
        // переносом первой добавленной в основную.
        fs.sel = Some(String::from("gone"));
        fs.extra = vec![String::from("c")];
        fs.anchor = None;
        fs.confirm = None;
        fs_prune_sel(&mut fs);
        assert_eq!(fs.sel.as_deref(), Some("c"), "набор непуст — sel обязателен");
        assert!(fs.extra.is_empty());
    }

    /// «Новая папка» одним входом ([`fs_new_folder`]): на «Этот компьютере» и
    /// при занятости — тихий выход **без** сокета. Успешный путь здесь намеренно
    /// не гоняется: он уходит `fs_spawn`'ом, а юнит-тест не должен поднимать
    /// ядро (имя и `sel_pending` проверяет другой тест через `fs_apply_reply`).
    #[test]
    fn new_folder_refuses_without_a_socket() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs_new_folder(&mut fs); // «Этот компьютер»: пути нет
        assert!(fs.pending.is_none());
        assert!(fs.input.is_empty());

        fs.path = String::from(r"C:\docs");
        fs.busy = true;
        fs_new_folder(&mut fs);
        assert!(fs.pending.is_none(), "занятость — без второго полёта");
        assert!(fs.input.is_empty(), "и строку ввода не трогаем");
    }

    /// Статусная строка при множественном выделении: число объектов и сумма
    /// размеров **файлов** (папки в сумму не входят — их размер не считаем).
    #[test]
    fn sel_info_counts_a_multi_selection() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.entries = vec![
            e("a.txt", false, 40, 0, 0),
            e("b.txt", false, 2, 0, 0),
            e("src", true, 0, 0, 0),
        ];
        fs_rebuild_view(&mut fs);
        fs.sel = Some(String::from("a.txt"));
        fs.extra = vec![String::from("b.txt"), String::from("src")];
        assert_eq!(
            fs_sel_info(&fs).as_deref(),
            Some("3 объекта · 42 Б"),
            "папка в сумму не входит"
        );

        fs.extra.push(String::from("d.txt")); // невидимая — в набор не попадает
        assert_eq!(fs_sel_info(&fs).as_deref(), Some("3 объекта · 42 Б"));
    }

    /// Shift+↑/↓ тянет диапазон ([`fs_sel_extend`]), обычная стрелка схлопывает
    /// (`fs_sel_move` → `fs_sel_at`). Шаг идёт от основной строки, поэтому
    /// повторный Shift+↓ растит набор вниз, а не прыгает между якорем и хвостом.
    #[test]
    fn shift_arrow_extends_instead_of_collapsing() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.entries = vec![
            e("a", false, 1, 0, 0),
            e("b", false, 2, 0, 0),
            e("c", false, 3, 0, 0),
            e("d", false, 4, 0, 0),
        ];
        fs_rebuild_view(&mut fs);
        fs.sel = Some(String::from("b"));
        fs.anchor = Some(String::from("b"));

        fs_sel_extend(&mut fs, 1); // Shift+↓ → c
        assert_eq!(fs.sel.as_deref(), Some("c"));
        assert_eq!(fs.extra, vec!["b".to_string()], "якорь остался в наборе");
        assert_eq!(fs.anchor.as_deref(), Some("b"));

        fs_sel_extend(&mut fs, 1); // Shift+↓ → d, шаг от c, не от якоря
        assert_eq!(fs.sel.as_deref(), Some("d"));
        assert_eq!(
            fs.extra,
            vec!["b".to_string(), "c".to_string()],
            "набор растёт вниз шагами от основной строки"
        );

        fs_sel_extend(&mut fs, -1); // Shift+↑ → c, диапазон b..c
        assert_eq!(fs.sel.as_deref(), Some("c"));
        assert_eq!(fs.extra, vec!["b".to_string()]);
        assert_eq!(fs.anchor.as_deref(), Some("b"), "Shift якорь не двигает");

        fs_sel_extend(&mut fs, -1); // Shift+↑ → b, назад на якорь: диапазон схлопывается
        assert_eq!(fs.sel.as_deref(), Some("b"));
        assert!(fs.extra.is_empty());
        assert_eq!(fs.anchor.as_deref(), Some("b"));

        // Шаг сверх якоря вниз: снова растёт, а не застревает.
        fs_sel_extend(&mut fs, 2); // b → d, диапазон b..d
        assert_eq!(fs.sel.as_deref(), Some("d"));
        assert_eq!(fs.extra, vec!["b".to_string(), "c".to_string()]);

        // Обычная стрелка после расширения — схлопывает, как в Windows
        // (вниз от нижнего края никуда не едем — clamp).
        fs_sel_move(&mut fs, 1);
        assert_eq!(fs.sel.as_deref(), Some("d"));
        assert!(fs.extra.is_empty());
        assert_eq!(fs.anchor.as_deref(), Some("d"));
        fs_sel_move(&mut fs, -1); // и двигается дальше уже по одной строке
        assert_eq!(fs.sel.as_deref(), Some("c"));
        assert_eq!(fs.anchor.as_deref(), Some("c"));

        // Выделения нет — расширение встаёт на край, как и обычная стрелка
        // (`fs_sel_move`: ↓ без выделения = первая строка), и назначает якорь.
        let mut empty = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        empty.entries = vec![e("x", false, 1, 0, 0), e("y", false, 2, 0, 0)];
        fs_rebuild_view(&mut empty);
        fs_sel_extend(&mut empty, 1);
        assert_eq!(empty.sel.as_deref(), Some("x"));
        assert_eq!(empty.anchor.as_deref(), Some("x"));
    }

    /// Type-ahead: поиск после текущей строки с закольцовкой, без учёта
    /// регистра (кириллица тоже); единственное совпадение — возврат к нему же.
    #[test]
    fn type_ahead_wraps_and_matches_case_insensitively() {
        let view = [
            e("Alpha.txt", false, 1, 0, 0),
            e("beta.log", false, 2, 0, 0),
            e("Гамма.md", false, 3, 0, 0),
            e("alpha2.txt", false, 4, 0, 0),
        ];

        // С выделения на первом — ищем дальше: «a» найдёт alpha2, а не Alpha.
        assert_eq!(fs_sel_by_char(&view, Some(0), 'a'), Some(3));
        // С последней строки — закольцовка на первую.
        assert_eq!(fs_sel_by_char(&view, Some(3), 'a'), Some(0));
        // Выделения нет — с начала.
        assert_eq!(fs_sel_by_char(&view, None, 'b'), Some(1));
        // Кириллица и заглавная буква — тот же случай, что строчная.
        assert_eq!(fs_sel_by_char(&view, Some(0), 'г'), Some(2));
        assert_eq!(fs_sel_by_char(&view, Some(3), 'A'), Some(0));
        // Единственное совпадение достижимо и с него же (нажатие буквы
        // остаётся на строке, когда идти дальше больше некуда).
        assert_eq!(fs_sel_by_char(&view, Some(1), 'b'), Some(1));
        // Нет совпадений — None, выбор не двигается.
        assert_eq!(fs_sel_by_char(&view, Some(0), 'z'), None);
        assert_eq!(fs_sel_by_char(&[], None, 'a'), None);
    }

    /// Прыжок схлопывает набор к найденной строке (не растит диапазон),
    /// двигает якорь и снимает метку удаления, если цель сменилась.
    #[test]
    fn type_ahead_jump_collapses_the_set() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.entries = vec![
            e("readme.txt", false, 1, 0, 0),
            e("rust.rs", false, 2, 0, 0),
            e("notes.md", false, 3, 0, 0),
        ];
        fs_rebuild_view(&mut fs);
        fs.sel = Some(String::from("readme.txt"));
        fs.extra = vec![String::from("rust.rs")];
        fs.anchor = Some(String::from("readme.txt"));
        fs.confirm = Some(vec![
            String::from("readme.txt"),
            String::from("rust.rs"),
        ]);

        fs_sel_first_char(&mut fs, 'r'); // readme → следующее «r» — rust.rs
        assert_eq!(fs.sel.as_deref(), Some("rust.rs"));
        assert!(fs.extra.is_empty(), "набор схлопнут, а не расширен");
        assert_eq!(fs.anchor.as_deref(), Some("rust.rs"));
        assert!(fs.confirm.is_none(), "метка удаления на чужой цели снята");
        assert!(fs.scroll_to_sel, "прыгнувшая строка доскроллена");

        // Буквы, которой не бывает в списке — ничего не меняется.
        fs_sel_first_char(&mut fs, 'z');
        assert_eq!(fs.sel.as_deref(), Some("rust.rs"));
    }

    /// Home/End прыгают на крайние строки **показанного** вида и просят
    /// доскроллить их в кадр; на пустом списке — тихо выходят.
    #[test]
    fn home_and_end_jump_to_the_edges() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.entries = vec![e("a", false, 0, 0, 0), e("b", false, 0, 0, 0), e("c", false, 0, 0, 0)];
        fs_rebuild_view(&mut fs);

        fs_sel_edge(&mut fs, false);
        assert_eq!(fs.sel.as_deref(), Some("a"), "Home — на первую строку");
        assert!(fs.scroll_to_sel);
        fs.scroll_to_sel = false;
        fs_sel_edge(&mut fs, true);
        assert_eq!(fs.sel.as_deref(), Some("c"), "End — на последнюю");
        fs_sel_edge(&mut fs, true);
        assert_eq!(fs.sel.as_deref(), Some("c"), "на краю — без изменений");

        let mut empty = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs_sel_edge(&mut empty, false);
        assert!(empty.sel.is_none(), "пустой список — не паника");
    }

    /// Имя для «новой папки»: свободное base, потом «(2)», «(3)» …; занятость
    /// проверяется без регистра (имена бывают русскими).
    #[test]
    fn unused_name_counts_like_windows() {
        let none: Vec<FsEntry> = Vec::new();
        assert_eq!(fs_unused_name(&none, "Новая папка"), "Новая папка");

        let one = vec![e("Новая папка", true, 0, 0, 0)];
        assert_eq!(fs_unused_name(&one, "Новая папка"), "Новая папка (2)");

        let two = vec![e("Новая папка", true, 0, 0, 0), e("новая папка (2)", true, 0, 0, 0)];
        assert_eq!(fs_unused_name(&two, "Новая папка"), "Новая папка (3)");
    }

    /// Отложенный приказ «выделить созданное» применяется на первом же
    /// листинге, где имя реально есть, и снимается в любом случае — иначе он
    /// прилип бы к чужому каталогу.
    #[test]
    fn pending_selection_applies_on_next_listing() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.path = String::from("C:\\tmp");
        fs.sel_pending = Some(String::from("Новая папка"));
        fs_apply_reply(
            &mut fs,
            FsReply::List(Ok(FsListing {
                path: String::from("C:\\tmp"),
                entries: vec![e("Новая папка", true, 0, 0, 0), e("b.txt", false, 1, 0, 0)],
            })),
        );
        assert_eq!(fs.sel.as_deref(), Some("Новая папка"));
        assert!(fs.scroll_to_sel, "свежая строка должна доскроллиться в кадр");
        assert!(fs.sel_pending.is_none(), "приказ снят после применения");

        // Имя не пришло (создание не удалось) — приказ не висит дальше.
        fs.sel_pending = Some(String::from("пропавшая"));
        fs_apply_reply(
            &mut fs,
            FsReply::List(Ok(FsListing {
                path: String::from("C:\\tmp"),
                entries: vec![e("b.txt", false, 1, 0, 0)],
            })),
        );
        assert!(fs.sel_pending.is_none());
    }

    /// Поиск — подстрока имени без учёта регистра, поверх фильтра «скрытые»;
    /// директории по-прежнему первыми, пустой запрос ничего не прячет.
    #[test]
    fn view_filters_by_query() {
        let list = vec![
            e("Report.txt", false, 1, 0, 0),
            e("report_final.md", false, 2, 0, 0),
            e("notes.txt", false, 3, 0, 0),
            e("REPORTS", true, 0, 0, 0),
            e("hidden_report", false, 4, 0, FS_ATTR_HIDDEN),
            e("Отчёт.docx", false, 5, 0, 0),
        ];
        let (view, hidden) = fs_build_view(&list, false, SORT_NAME, false, "report");
        assert_eq!(hidden, 1, "скрытые считаются всегда, даже под запросом");
        let got = names(&view);
        assert_eq!(got.len(), 3, "REPORTS + Report.txt + report_final.md");
        assert_eq!(got[0], "REPORTS", "директории первыми и под запросом");
        assert!(got.contains(&"Report.txt"));
        assert!(got.contains(&"report_final.md"));
        assert!(!got.contains(&"hidden_report"), "скрытый не виден");
        assert!(!got.contains(&"notes.txt"), "не совпадает — не показан");

        // Пустой запрос — весь видимый список.
        let (all, _) = fs_build_view(&list, false, SORT_NAME, false, "");
        assert_eq!(all.len(), 5, "5 видимых из 6 записей");

        // Кириллица тоже без учёта регистра.
        let (cyr, _) = fs_build_view(&list, false, SORT_NAME, false, "ОТЧЁТ");
        assert_eq!(cyr.len(), 1);
        assert_eq!(cyr[0].name, "Отчёт.docx");
    }

    /// Смена запроса снимает выделение, если его строка больше не видна, —
    /// цель, которой нет в списке, нельзя оставлять под Delete/F2. Видимое
    /// выделение переживает чистку.
    #[test]
    fn query_change_drops_invisible_selection() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.entries = vec![e("alpha.txt", false, 1, 0, 0), e("beta.txt", false, 2, 0, 0)];
        fs_rebuild_view(&mut fs);
        fs.sel = Some(String::from("alpha.txt"));
        fs.confirm = Some(vec![String::from("alpha.txt")]);

        fs.query = String::from("beta");
        fs_query_changed(&mut fs);
        assert_eq!(fs.view.len(), 1);
        assert!(fs.sel.is_none(), "alpha в результат не попала");
        assert!(fs.confirm.is_none(), "метка удаления снята вместе с ней");
        assert!(
            fs.status.contains("1 совпадение по запросу"),
            "статус называет число и склоняет: {}",
            fs.status
        );

        fs.query = String::new();
        fs.sel = Some(String::from("beta.txt"));
        fs_query_changed(&mut fs);
        assert_eq!(fs.sel.as_deref(), Some("beta.txt"), "видимое выделение не трогаем");
        assert_eq!(fs.status, "2 объекта", "склонение: 2 объекта");
    }

    /// Счётчики склоняются по-русски, включая ловушку 11–14.
    #[test]
    fn counts_pluralize() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.entries = vec![e("a", false, 0, 0, 0)];
        fs_rebuild_view(&mut fs);
        assert_eq!(fs_counts(&fs), "1 объект");
        fs.entries.push(e("b", false, 0, 0, 0));
        fs_rebuild_view(&mut fs);
        assert_eq!(fs_counts(&fs), "2 объекта");
        fs.entries = (0..11).map(|i| e(&format!("f{}", i), false, 0, 0, 0)).collect();
        fs_rebuild_view(&mut fs);
        assert_eq!(fs_counts(&fs), "11 объектов");
        assert_eq!(fs_plural(14, "x", "y", "z"), "z", "14 — не «y»");
        assert_eq!(fs_plural(21, "x", "y", "z"), "x");
        assert_eq!(fs_plural(22, "x", "y", "z"), "y");
    }

    /// Строки свойств файла: тип, расположение, полный путь, размер с байтами,
    /// дата и атрибуты; у папки размерной строки нет (мы его не считаем —
    /// отсутствие честнее, чем «0 Б»).
    #[test]
    fn props_rows_describe_file_and_folder() {
        let file = FsEntry {
            name: String::from("report.txt"),
            is_dir: false,
            size: 2048,
            mtime: 1_700_000_000,
            attrs: FS_ATTR_HIDDEN,
            ..FsEntry::default()
        };
        let rows = fs_props_rows(r"C:\docs\report.txt", &file);
        let get = |k: &str| {
            rows.iter()
                .find(|(kk, _)| kk == k)
                .map(|(_, v)| v.as_str())
                .unwrap_or("<нет строки>")
        };
        assert_eq!(get("Тип"), "TXT-файл");
        assert_eq!(get("Расположение"), r"C:\docs");
        assert_eq!(get("Полный путь"), r"C:\docs\report.txt");
        assert_eq!(get("Размер"), "2.0 КБ (2048 байт)");
        assert_ne!(get("Изменён"), "—", "mtime задан — дата должна быть");
        assert_eq!(get("Атрибуты"), "скрытый");

        let dir = FsEntry {
            name: String::from("docs"),
            is_dir: true,
            ..FsEntry::default()
        };
        let rows = fs_props_rows(r"C:\docs", &dir);
        assert!(
            !rows.iter().any(|(k, _)| k == "Размер"),
            "у папки нет строки размера"
        );
        assert_eq!(
            rows.iter().find(|(k, _)| k == "Тип").unwrap().1,
            "Папка"
        );
        assert_eq!(
            rows.iter().find(|(k, _)| k == "Атрибуты").unwrap().1,
            "обычный"
        );
    }

    /// Свойства диска: три цифры объёма и проценты; без `total` (старое ядро
    /// не прислало) блок объёма не показывается вовсе, а не врёт нулями.
    #[test]
    fn props_rows_describe_drive() {
        let drive = FsEntry {
            name: String::from("C:\\"),
            is_dir: true,
            dtype: vanguard_os_lib::ipc::DRIVE_FIXED,
            label: String::from("System"),
            fs_type: String::from("NTFS"),
            total: 4096,
            free: 1024,
            ..FsEntry::default()
        };
        let rows = fs_props_rows("C:\\", &drive);
        let get = |k: &str| {
            rows.iter()
                .find(|(kk, _)| kk == k)
                .map(|(_, v)| v.as_str())
                .unwrap_or("<нет строки>")
        };
        assert_eq!(get("Тип"), "Локальный диск");
        assert_eq!(get("Метка тома"), "System");
        assert_eq!(get("Файловая система"), "NTFS");
        assert_eq!(get("Общий объём"), "4.0 КБ");
        assert_eq!(get("Занято"), "3.0 КБ");
        assert_eq!(get("Свободно"), "1.0 КБ (25 %)");

        let bare = FsEntry {
            name: String::from("D:\\"),
            is_dir: true,
            ..FsEntry::default()
        };
        let rows = fs_props_rows("D:\\", &bare);
        assert!(
            !rows.iter().any(|(k, _)| k == "Общий объём"),
            "total = 0 — блок объёма скрыт"
        );
        assert_eq!(
            rows.iter().find(|(k, _)| k == "Метка тома").unwrap().1,
            "—",
            "пустая метка — прочерк, а не пустая ячейка"
        );
    }

    /// Диалог берёт снимок: открылся — и переживает обновление списка; имя,
    /// которого больше нет в `view`, не открывает ничего.
    #[test]
    fn props_open_snapshots_the_entry() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.path = String::from(r"C:\docs");
        fs.entries = vec![e("a.txt", false, 10, 0, 0)];
        fs_rebuild_view(&mut fs);

        fs_props_open(&mut fs, "a.txt");
        match fs.props.as_ref().expect("свойства открыты") {
            FsProps::One { path, entry } => {
                assert_eq!(path, r"C:\docs\a.txt");
                assert_eq!(entry.name, "a.txt");
            }
            FsProps::Group { .. } => panic!("одна строка — одиночный диалог"),
        }

        // Список обновился и записи больше — диалог держит свой снимок.
        fs.entries.clear();
        fs_rebuild_view(&mut fs);
        let snap = fs.props.as_ref().expect("снимок на месте");
        let FsProps::One { entry, .. } = snap else {
            panic!("снимок переживает перечитывание каталога");
        };
        assert_eq!(entry.name, "a.txt");

        // Чужое имя (например, ушедшее под фильтр) — молча ничего.
        fs_props_open(&mut fs, "пропавшая.txt");
        let FsProps::One { entry, .. } = fs.props.as_ref().unwrap() else {
            panic!("чужое имя не должно менять снимок");
        };
        assert_eq!(entry.name, "a.txt");
    }

    /// Alt+Enter по набору: две строки — сводный снимок с записями и
    /// каталогом, одна — прежний одиночный, пусто — ничего (и открытый
    /// диалог не закрывается). Ни один путь не доходит до сокета.
    #[test]
    fn props_open_sel_builds_a_group_snapshot() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.path = String::from(r"C:\docs");
        fs.entries = vec![e("a.txt", false, 10, 0, 0), e("b.txt", false, 20, 0, 0), e("sub", true, 0, 0, 0)];
        fs_rebuild_view(&mut fs);

        fs_props_open_sel(&mut fs);
        assert!(fs.props.is_none(), "без выделения диалог не открывается");

        fs.sel = Some(String::from("a.txt"));
        fs_props_open_sel(&mut fs);
        assert!(
            matches!(fs.props, Some(FsProps::One { .. })),
            "одиночное выделение — прежний диалог"
        );

        fs.extra = vec![String::from("sub"), String::from("b.txt")];
        fs_props_open_sel(&mut fs);
        match fs.props.as_ref().expect("набор открыт") {
            FsProps::Group {
                location,
                entries,
            } => {
                assert_eq!(location, r"C:\docs");
                assert_eq!(entries.len(), 3, "только видимые строки набора");
            }
            FsProps::One { .. } => panic!("множественное выделение — сводный диалог"),
        }
        assert!(fs.pending.is_none(), "сокет не открывается");
    }

    /// Строки сводного диалога: счёт объектов/папок/файлов, суммарный размер
    /// **только файлов** (у папок его не считаем), расположение. Пустой
    /// каталог или набор из одних папок — без строки размера, пустое
    /// расположение («Этот компьютер») — без строки расположения.
    #[test]
    fn props_group_rows_count_files_and_folders() {
        let entries = vec![
            e("a.txt", false, 10, 0, 0),
            e("sub", true, 0, 0, 0),
            e("b.bin", false, 2048, 0, 0),
        ];
        let rows = fs_props_group_rows(&entries, r"C:\docs");
        let get = |k: &str| {
            rows.iter()
                .find(|(kk, _)| kk == k)
                .map(|(_, v)| v.as_str())
                .unwrap_or("<нет строки>")
        };
        assert_eq!(get("Объектов"), "3 объекта");
        assert_eq!(get("Папок"), "1");
        assert_eq!(get("Файлов"), "2");
        assert_eq!(get("Суммарный размер"), "2.0 КБ (2058 байт)");
        assert_eq!(get("Расположение"), r"C:\docs");

        // Одни папки и пустое расположение — соответствующих строк нет.
        let folders = vec![e("sub", true, 0, 0, 0), e("other", true, 0, 0, 0)];
        let rows = fs_props_group_rows(&folders, "");
        assert!(
            !rows.iter().any(|(k, _)| k == "Суммарный размер"),
            "размера папок мы не знаем — строка не появляется"
        );
        assert!(!rows.iter().any(|(k, _)| k == "Расположение"));
        assert_eq!(
            rows.iter().find(|(k, _)| k == "Объектов").unwrap().1,
            "2 объекта"
        );
    }

    /// Вставка кладёт копию **рядом с источником**: в текущий каталог уходит
    /// только имя источника, а не весь его путь.
    #[test]
    fn paste_dst_uses_name_in_current_dir() {
        assert_eq!(fs_paste_dst(r"C:\docs", r"D:\src\a.txt"), r"C:\docs\a.txt");
        // Каталог с хвостовым слэшем — без двойного разделителя.
        assert_eq!(fs_paste_dst(r"C:\", r"D:\src\a.txt"), r"C:\a.txt");
    }

    /// Корень диска в буфер не кладётся (и с «Этот компьютера», где имя диска
    /// — уже путь): иначе вставка всегда падала бы в ядре. Обычный файл —
    /// кладётся, путь запоминается **на момент копирования**.
    #[test]
    fn clip_set_refuses_drive_root() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs_clip_set(&mut fs, &[String::from(r"C:\")], false);
        assert!(fs.clip.is_none());
        assert!(!fs.failed, "отказ — не ошибка ядра, красным не красим");

        fs.path = String::from(r"C:\docs");
        fs_clip_set(&mut fs, &[String::from("a.txt")], true);
        let clip = fs.clip.as_ref().expect("файл в буфер кладётся");
        assert_eq!(clip.paths, vec![r"C:\docs\a.txt".to_string()]);
        assert!(clip.cut, "Ctrl+X помечает перенос");
    }

    /// Множественный буфер: несколько путей, корни дисков отфильтровываются
    /// поодиночке (один плохой не портит весь набор), счёт в статусе честный.
    #[test]
    fn clip_set_takes_the_whole_selection() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.path = String::from(r"C:\docs");
        fs_clip_set(
            &mut fs,
            &[String::from("a.txt"), String::from("sub")],
            false,
        );
        let clip = fs.clip.as_ref().expect("набор кладётся");
        assert_eq!(
            clip.paths,
            vec![
                r"C:\docs\a.txt".to_string(),
                r"C:\docs\sub".to_string()
            ]
        );
        assert!(!clip.cut);

        // Диск + файл: диск отбрасывается, файл остаётся, статус говорит про
        // пропущенный корень. Каталог здесь «Этот компьютер» — у него путя нет,
        // имя файла и есть путь (как у диска).
        fs.clip = None;
        fs.path = String::new();
        fs_clip_set(&mut fs, &[String::from(r"C:\"), String::from(r"D:\")], false);
        assert!(fs.clip.is_none(), "одни корни — в буфер нечего класть");
        fs_clip_set(&mut fs, &[String::from(r"C:\"), String::from("file.txt")], false);
        let clip = fs.clip.as_ref().expect("файл пережил отсев корня");
        assert_eq!(clip.paths, vec![String::from("file.txt")]);
        assert!(fs.status.contains("пропущены"));
    }

    /// Три отказа вставки **без IPC**: пустой буфер, «Этот компьютер»
    /// (вставлять некуда) и уже идущий запрос. Ни один из них не должен ни
    /// отправить сокет, ни потерять буфер, ни оставить флаг переноса.
    #[test]
    fn paste_refuses_without_touching_network() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs_paste(&mut fs);
        assert!(fs.clip.is_none());
        assert!(fs.status.contains("Буфер обмена пуст"));

        fs.clip = Some(FsClip {
            paths: vec![String::from(r"D:\src\a.txt")],
            cut: true,
        });
        fs_paste(&mut fs);
        assert_eq!(
            fs.clip.as_ref().unwrap().paths,
            vec![r"D:\src\a.txt".to_string()]
        );
        assert!(fs.status.contains("Этот компьютер"));
        assert!(!fs.clip_cut_on_ok);

        fs.path = String::from(r"C:\docs");
        fs.busy = true;
        fs_paste(&mut fs);
        assert!(fs.clip.is_some(), "отказ по занятости буфер не гасит");
        assert!(!fs.clip_cut_on_ok, "нешедший запрос флаг не оставляет");

        // Источник уже в текущем каталоге — ни одного запроса, буфер цел.
        fs.busy = false;
        fs.clip = Some(FsClip {
            paths: vec![String::from(r"C:\docs\a.txt")],
            cut: false,
        });
        fs_paste(&mut fs);
        assert!(fs.clip.is_some());
        assert!(!fs.clip_cut_on_ok);
        assert!(fs.status.contains("уже в этом каталоге"));
        assert!(fs.pending.is_none(), "сокет не открывается");
    }

    /// Ошибка массовой операции вычищает очередь: частично выполненное
    /// дальнейшее тащить нельзя — F5 покажет, что реально осталось. Ветка
    /// `Mutated/Err` сокета не открывает, поэтому тест идёт без ядра.
    #[test]
    fn failed_mutation_drains_the_batch_queue() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.queue = vec![
            Request::FsDelete {
                path: String::from(r"C:\docs\a.txt"),
            },
            Request::FsDelete {
                path: String::from(r"C:\docs\b.txt"),
            },
        ];
        fs_apply_reply(
            &mut fs,
            FsReply::Mutated {
                clear_sel: true,
                result: Err(String::from("отказано")),
            },
        );
        assert!(fs.queue.is_empty(), "остаток массовой операции снят");
        assert!(fs.failed);
    }

    /// Перенос гасит буфер только при успехе; копирование — никогда.
    #[test]
    fn clip_settle_clears_only_a_successful_cut() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.clip = Some(FsClip {
            paths: vec![String::from(r"D:\a.txt")],
            cut: true,
        });
        fs.clip_cut_on_ok = true;
        fs_clip_settle(&mut fs, false);
        assert!(fs.clip.is_some(), "ошибка вставки сохраняет вырезанное");
        assert!(!fs.clip_cut_on_ok, "флаг снимается в любом случае");

        fs.clip_cut_on_ok = true;
        fs_clip_settle(&mut fs, true);
        assert!(fs.clip.is_none(), "успешный перенос гасит буфер");

        // Копирование: флаг не выставлен — гасить нечего.
        fs.clip = Some(FsClip {
            paths: vec![String::from(r"D:\a.txt")],
            cut: false,
        });
        fs_clip_settle(&mut fs, true);
        assert!(fs.clip.is_some(), "копирование буфер оставляет");
    }

    /// Ответ ядра с ошибкой — ветка `Mutated/Err` в [`fs_apply_reply`]:
    /// буфер остаётся, флаг снимается. Ветка ошибки не запускает листинг,
    /// поэтому тест обходится без сокета.
    #[test]
    fn failed_mutation_keeps_the_clip() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.clip = Some(FsClip {
            paths: vec![String::from(r"D:\a.txt")],
            cut: true,
        });
        fs.clip_cut_on_ok = true;
        fs_apply_reply(
            &mut fs,
            FsReply::Mutated {
                clear_sel: false,
                result: Err(String::from("занято")),
            },
        );
        assert!(fs.clip.is_some());
        assert!(!fs.clip_cut_on_ok);
        assert!(fs.failed);
    }

    /// Метка вырезанного: полный путь строки против буфера, без учёта
    /// регистра (в Windows регистр путей не значим); копирование — не перенос —
    /// строку не гасит.
    #[test]
    fn cut_rows_match_the_buffer_by_path() {
        let mut fs = FsExplorer::new(Arc::new(AtomicUsize::new(0)));
        fs.path = String::from(r"C:\docs");
        fs.clip = Some(FsClip {
            paths: vec![String::from(r"C:\docs\a.txt")],
            cut: true,
        });
        assert!(fs_is_cut(&fs, "a.txt"));
        assert!(fs_is_cut(&fs, "A.TXT"), "регистр путей не значим");
        assert!(!fs_is_cut(&fs, "b.txt"));
        fs.clip.as_mut().unwrap().cut = false;
        assert!(!fs_is_cut(&fs, "a.txt"), "скопированное не гаснет");
    }

    /// Колонки «Тип»/«Размер»/«Дата»: подписи проводника и особые случаи диска.
    #[test]
    fn fmt_columns_cover_folders_files_and_drives() {
        assert_eq!(fs_fmt_type(&e("src", true, 0, 0, 0)), "Папка");
        assert_eq!(fs_fmt_type(&e("notes.TXT", false, 0, 0, 0)), "TXT-файл");
        assert_eq!(fs_fmt_type(&e("README", false, 0, 0, 0)), "Файл");
        // «Расширение» длиннее 8 символов — это не тип файла, а точка в имени:
        // колонка не должна несть трёхсловный бред.
        assert_eq!(fs_fmt_type(&e("archive.tar.longextract", false, 0, 0, 0)), "Файл");

        let drive = FsEntry {
            name: String::from("C:\\"),
            is_dir: true,
            free: 1024 * 1024,
            total: 4 * 1024 * 1024,
            fs_type: String::from("NTFS"),
            ..FsEntry::default()
        };
        assert!(drive.is_drive());
        assert_eq!(fs_fmt_size(&drive), "1.0 МБ", "у диска — свободное место");
        assert_eq!(fs_fmt_date(&drive), "NTFS", "у диска вместо даты — ФС");
        assert_eq!(fs_fmt_type(&drive), "Диск", "dtype=0 — «Диск», не паника");
        assert_eq!(fs_fmt_size(&e("p", true, 0, 0, 0)), "—", "папка без размера");
    }
}
