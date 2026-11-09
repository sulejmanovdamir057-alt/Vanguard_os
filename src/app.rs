use std::collections::VecDeque;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender}; // Объединенный импорт каналов
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use glob::glob;
use rand::Rng;

// Подключение внутренних модулей проекта
use vanguard_os_lib::ai_core::{AiEvent, VanguardAction, configured_model, configured_url};
use vanguard_os_lib::core::apps;
use vanguard_os_lib::core::telemetry::{NetRate, SystemMetrics};
use vanguard_os_lib::core::shell::{script_id_from_path, ShellAction, VanguardShell};
use vanguard_os_lib::ipc::{DeviceEntry, DeviceView, FsEntry, FsFile, FsListing, NetAdapter, NetView, NetWifi, Request, VirtualDriver};
use crate::desktop::{Desktop, DesktopHost, DesktopIntent, INPUT_FIELD_ID};
use crate::settings::{self, AppSettings};
use crate::ui_window::{VanguardWindows, WindowId};

/// Проводник «Файлы»: состояние окна, IPC-хелперы `fs_*` и само окно. Дочерний
/// модуль, а не братский — ему нужны приватные поля `VanguardOSApp` (см. шапку
/// модуля): private-видимость распространяется на предка и его потомков.
mod fs_explorer;
use fs_explorer::FsExplorer;

/// Окно «Таблица» — «Кофис»: сетка с формулами, свой CSV и настоящие XLSX.
mod sheets;
use sheets::Sheets;

/// Окно «Документ» — «Кофис», этап 2: текст с заголовками/жирным/курсивом,
/// настоящие `.docx` (движок в lib, `core::doc`).
mod document;
use document::Document;


/// Файл заметков блокнота. Пишется относительно CWD — как и все артефакты проекта.
const NOTES_FILE: &str = "vanguard_notes.txt";

/// Сколько авто-повторов делает вайбкодинг-цикл, когда скрипт упал: столько же
/// автопопыток «почини и перезапусти» после первой ошибки. Лимит обязателен —
/// без него модель, чей код падает детерминированно (например ModuleNotFoundError
/// на несуществующий модуль), повторяла бы одну и ту же ошибку вечно.
/// Сбрасывается при новом пользовательском запросе (см. `send_ai_query`).
const REPAIR_LIMIT: u8 = 2;

/// Прогулка по истории команд: `dir` = -1 (↑, старше) или +1 (↓, новее). За последней
/// командой вниз — пустой черновик. Текст поля заменяется, курсор — в конец.
///
/// Свободная функция, а не метод: вызывается из замыкания окна терминала, где
/// `&mut self` целиком уже занят отрисовкой этого окна — здесь заимствуются
/// только три нужных поля, и это компилируется.
fn walk_history(
    history: &[String],
    hist_pos: &mut Option<usize>,
    input: &mut String,
    dir: i32,
    ctx: &egui::Context,
) {
    if history.is_empty() {
        return;
    }
    let len = history.len();
    let pos = hist_pos.unwrap_or(len);
    let new_pos = if dir < 0 { pos.saturating_sub(1) } else { (pos + 1).min(len) };
    if new_pos < len {
        *input = history[new_pos].clone();
        *hist_pos = Some(new_pos);
    } else {
        input.clear();
        *hist_pos = None;
    }
    // egui держит курсор там, где был: после подстановки ставим его в конец,
    // иначе править просмотренную команду неудобно.
    let n = input.chars().count();
    if let Some(mut state) = egui::TextEdit::load_state(ctx, egui::Id::new(INPUT_FIELD_ID)) {
        let end = egui::text::CCursor::new(n);
        state.cursor = egui::text::CCursorRange::one(end).into();
        state.store(ctx, egui::Id::new(INPUT_FIELD_ID));
    }
}

/// Порт и адрес браузера (стадия 1): FastAPI-сервер живёт отдельным процессом
/// python, оболочка его только поднимает при первом открытии; уже поднятый
/// экземпляр переиспользуется (порт проверяется до спавна).
const BROWSER_URL: &str = "http://127.0.0.1:8787";

fn browser_port_open() -> bool {
    std::net::TcpStream::connect_timeout(
        &"127.0.0.1:8787".parse::<std::net::SocketAddr>().unwrap(),
        Duration::from_millis(150),
    )
    .is_ok()
}

/// Открывает браузер: сервер уже поднят — сразу sys_open, нет — стартуем
/// `python browser/server.py` (окно консоли не рисуем) и ждём порт до 5 с.
/// CWD наследуется от оболочки — там и лежит browser/server.py.
fn browser_open_system() -> String {
    if !browser_port_open() {
        let spawned = std::process::Command::new("python")
            .arg("browser/server.py")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if let Err(e) = spawned {
            return format!("Браузер: не удалось запустить server.py: {}\n", e);
        }
        // uvicorn стартует ~0.5–1 с (плюс импорт FastAPI) — опрашиваем порт.
        let mut ok = false;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            if browser_port_open() {
                ok = true;
                break;
            }
        }
        if !ok {
            return String::from(
                "Браузер: сервер не поднялся за 5 с — проверьте pip install fastapi uvicorn\n",
            );
        }
    }
    match sys_open(BROWSER_URL) {
        Ok(()) => format!("Браузер: открыт {}\n", BROWSER_URL),
        Err(e) => format!("Браузер: {}\n", e),
    }
}

/// Чем закончился запуск приложения: мгновенный PID либо фоновая C#-сборка в
/// ядре — её итог придёт токеном в чат, как у `/run`.
enum AppLaunch {
    Pid(u32),
    Pending,
}

/// Один IPC-запрос в ядро: сериализация + `ipc_client::call`. Текст `Ok`
/// возвращается как есть, `Err` — уже обрезанный (без переводов строки).
fn core_call(req: &Request) -> Result<String, String> {
    let json = serde_json::to_string(req).map_err(|e| format!("сериализация: {}", e))?;
    let reply = crate::ipc_client::call(&json);
    if reply.ok {
        Ok(reply.text)
    } else {
        Err(reply.text.trim().to_string())
    }
}

/// Итог фоновой задачи в чат: канал шелла, иначе stdout — тот же фолбэк, что
/// в `shell.rs`. Писать из потока в `ai_text_area` нельзя, канал — единственный
/// безопасный путь.
fn bg_report(log_tx: &Option<Sender<AiEvent>>, line: String) {
    match log_tx {
        Some(tx) => {
            let _ = tx.send(AiEvent::Token(line));
        }
        None => println!("{}", line),
    }
}

/// Относительная цель терминала — от текущего каталога (`term_cwd`); URL и
/// абсолютные пути уходят как есть. Выделено из `open_target`, чтобы тем же
/// разбором пользовался `runas`.
fn resolve_term(cwd: &str, target: &str) -> String {
    let p = std::path::Path::new(target);
    if target.contains("://") || p.is_absolute() || cwd.is_empty() {
        target.to_string()
    } else {
        format!("{}\\{}", cwd, target)
    }
}

/// Человекочитаемая скорость из байт/с для строк адаптеров и графика.
/// Порог 1024 — те же КБ/МБ, что в сетевых окнах Windows.
fn fmt_bps(bps: u64) -> String {
    if bps >= 1024 * 1024 {
        format!("{:.1} МБ/с", bps as f64 / (1024.0 * 1024.0))
    } else if bps >= 1024 {
        format!("{:.1} КБ/с", bps as f64 / 1024.0)
    } else {
        format!("{} Б/с", bps)
    }
}

/// Общий запускатель всех трёх точек («Пуск»/«Все приложения», окно «Приложения»,
/// терминальный `start`). Свободная функция, а не метод — тот же приём, что
/// `walk_history` и `fs_*`: окно «Приложения» зовёт её **изнутри замыкания**,
/// где по методу потребовался бы весь `&mut self` вместе с уже занятым
/// `self.windows.apps`; здесь заимствуются только поля. Строка «сборка в ядре…»
/// пишется в чат сразу, итог — токеном из потока.
fn launch_app_soft(
    chat: &mut String,
    bg: &Arc<AtomicUsize>,
    log_tx: &Option<Sender<AiEvent>>,
    app: &apps::AppInfo,
) -> Result<AppLaunch, String> {
    if !apps::is_cs(&app.manifest.entry)
        && !apps::is_go(&app.manifest.entry)
        && !apps::is_java(&app.manifest.entry)
    {
        return apps::launch_app(app).map(AppLaunch::Pid);
    }
    // Скомпилированные входы (C#/Go/Java) собирает ядро — секунды, поэтому в фоне
    // и под bg_tasks, кадр не держим; итог придёт токеном в чат.
    let dir = app.dir.to_string_lossy().into_owned();
    let entry = app.manifest.entry.clone();
    let (req, tag) = if apps::is_cs(&entry) {
        (Request::RunCsApp { dir, entry }, "C#")
    } else if apps::is_java(&entry) {
        (Request::RunJavaApp { dir, entry }, "JAVA")
    } else {
        (Request::RunGoApp { dir, entry }, "GO")
    };
    let name = app.manifest.name.clone();
    chat.push_str(&format!(">> {}: «{}» — сборка в ядре…\n", tag, name));
    bg.fetch_add(1, Ordering::SeqCst);
    let tx = log_tx.clone();
    let own_bg = Arc::clone(bg);
    std::thread::spawn(move || {
        let line = match core_call(&req) {
            Ok(pid) => format!("▶ Запущено: {} (PID {})\n", name, pid.trim()),
            Err(e) => format!(">> {} FAILED: {}\n", tag, e),
        };
        bg_report(&tx, line);
        own_bg.fetch_sub(1, Ordering::SeqCst);
    });
    Ok(AppLaunch::Pending)
}

/// Реестр сгенерированных скриптов, свежие сверху — раздел «Рекомендуется»
/// меню «Пуск». ID берём тем же разбором имени, что и шелл (`/run <id>`).
fn recent_scripts_scan() -> Vec<(String, String)> {
    let mut items: Vec<(std::time::SystemTime, String, String)> = Vec::new();
    if let Ok(paths) = glob("vanguard_gen_*.py") {
        for p in paths.flatten() {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let id = script_id_from_path(&name).unwrap_or_default();
            let mtime = std::fs::metadata(&p).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            items.push((mtime, id, name));
        }
    }
    items.sort_by_key(|a| std::cmp::Reverse(a.0));
    items.into_iter().take(6).map(|(_, id, name)| (id, name)).collect()
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum BootStage { BarLoading, KernelLogs, Ready, Explosion, Desktop }

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum CleanerState { Idle, ScanSwap, EraseCache, OptimizeVram, Completed }

pub struct Particle { pub x: f32, pub y: f32, pub vx: f32, pub vy: f32, pub life: f32 }

/// "http://localhost:11434/v1/chat/completions" -> ("localhost", 11434).
/// Нужен только для пробника бэкенда: грузить полноценный URL-парсер
/// ради одного host:port не стоит. Статус-строка стола берёт его из desktop.rs.
pub(crate) fn endpoint_host_port(url: &str) -> (String, u16) {
    let no_scheme = url.split("://").nth(1).unwrap_or(url);
    let authority = no_scheme.split('/').next().unwrap_or(no_scheme);
    if let Some((host, port)) = authority.rsplit_once(':') {
        if let Ok(port) = port.parse::<u16>() {
            return (host.to_string(), port);
        }
    }
    (authority.to_string(), 80)
}

/// Открыть ссылку или файл штатным обработчиком системы — как двойной клик
/// в Проводнике. На Windows `explorer.exe` принимает и путь, и URL и делает
/// это через ShellExecute; сам `cmd /c start` намеренно не берётся, потому
/// что cmd перечитывает свою командную строку и `&` из query URL ушёл бы
/// на разбор как разделитель команд.
pub(crate) fn sys_open(target: &str) -> Result<(), String> {
    // Кавычки вычищаем: закрытая ими часть пошла бы на разбор cmd-а,
    // а в путях Windows они и вовсе запрещены.
    let clean = target.replace('"', "");
    #[cfg(windows)]
    let mut cmd = std::process::Command::new("explorer.exe");
    #[cfg(not(windows))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(&clean);
    match cmd.spawn() {
        // Без ожидания: обработчик — чужой процесс, ждать его закрытия нельзя,
        // это заморозило бы кадр рендера.
        Ok(_) => Ok(()),
        Err(e) => Err(format!("не удалось запустить обработчик: {}", e)),
    }
}

/// Ссылки из ленты чата: до пяти штук, в порядке появления, без дублей.
/// Байтовый проход вместо regex — зовётся каждый кадр, а компилировать
/// выражение ради одного `find("http")` нечем оправдать.
fn chat_links(text: &str) -> Vec<String> {
    const MAX: usize = 5;
    const STOP: &[u8] = b"\"'<>`()";
    let bytes = text.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while out.len() < MAX && i + 4 <= bytes.len() {
        if !bytes[i..i + 4].eq_ignore_ascii_case(b"http") {
            i += 1;
            continue;
        }
        // Схема обязательна: «http» внутри слова (httpd) ссылкой не является.
        let head = if bytes[i + 4..].starts_with(b"://") {
            7 // http://
        } else if i + 8 <= bytes.len() && bytes[i + 4..i + 8].eq_ignore_ascii_case(b"s://") {
            8 // https://
        } else {
            i += 4;
            continue;
        };
        let start = i;
        let mut j = i + head;
        // Конец ссылки — пробел либо кавычка/скобка; хвостовую пунктуацию
        // (запятая, точка в конце предложения) срезаем.
        while j < bytes.len() && !bytes[j].is_ascii_whitespace() && !STOP.contains(&bytes[j]) {
            j += 1;
        }
        let url = text[start..j].trim_end_matches(|c: char| ".,;:!?]}".contains(c));
        if url.len() > head && !out.iter().any(|u| u == url) {
            out.push(url.to_string());
        }
        i = j;
    }
    out
}

/// Полоса ссылок под лентой чата: внутри `TextEdit` ссылки некликабельны,
/// поэтому место им — кнопками сразу под ним. `err` живёт отдельно от чата:
/// писать в него строки из окна во время стрима перетёр бы маркер превью.
fn draw_chat_links(ui: &mut egui::Ui, text: &str, err: &mut String) {
    let links = chat_links(text);
    if links.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new("ссылки:").size(10.0).weak());
        for url in &links {
            if ui
                .small_button(egui::RichText::new(url.as_str()).size(11.0))
                .clicked()
            {
                match sys_open(url) {
                    Ok(()) => err.clear(),
                    Err(e) => *err = format!("{} — {}", url, e),
                }
            }
        }
        if !err.is_empty() {
            ui.label(
                egui::RichText::new(err.as_str())
                    .size(10.0)
                    .color(egui::Color32::from_rgb(255, 96, 96)),
            );
        }
    });
}

/// Всплывающее уведомление в правом нижнем углу: для событий, о которых
/// человек мог не знать — ответ ИИ пришёл, пока он сидел в другом окне.
struct Toast {
    text: String,
    born: std::time::Instant,
}

/// Опорные размеры окна и центр заставки — те же числа, что уходят в
/// `ViewportBuilder::with_inner_size` (см. `main.rs`). Стол больше не привязан
/// к ним: он берёт реальный вьюпорт каждый кадр, а отсюда считаются пропорции
/// логотипа. На 1024×768 всё стоит ровно там же, что и до адаптивной
/// раскладки — это и есть опорная точка для всех констант раскладки.
pub const BASE_W: f32 = 1024.0;
pub const BASE_H: f32 = 768.0;
const BASE_CX: f32 = 512.0;
const BASE_CY: f32 = 284.0;

pub struct VanguardOSApp {
    /// Размер реального вьюпорта (обновляется каждый кадр в `update`) и центр,
    /// от которого рисуется логотип заставки. Не константы: в развёрнутом и
    /// полноэкранном окне они должны следовать за экраном.
    win_w: f32,
    win_h: f32,
    cx: f32,
    cy: f32,
    /// Текущий этап загрузки; пока не наступил `Desktop`, рисуется заставка.
    pub boot_stage: BootStage,
    /// Прогресс полосы `BarLoading` в процентах (0..100).
    progress: f32,
    /// Фаза вращения орбитального кольца вокруг логотипа.
    angle: f32,
    /// Клавиша нажата на заставке — следующий кадр усиливает глитч.
    user_glitch_trigger: bool,
    /// Частицы взрыва логотипа при переходе к рабочему столу.
    particles: Vec<Particle>,
    /// Смещение логотипа и цвет в рамках текущего глитча (ноль, когда глитча нет).
    current_dx: f32,
    current_dy: f32,
    current_logo_color: egui::Color32,
    is_glitching_now: bool,
    /// Лог загрузки: `system_logs` — весь текст, `log_lines` — последние 4 строки на экране.
    system_logs: Vec<&'static str>,
    log_lines: Vec<String>,
    current_log_index: usize,
    /// Строка ввода команд и буфер вывода чата (рисует desktop.rs).
    user_input: String,
    ai_text_area: String,
    /// Панель ИИ справа (Copilot-стиль, Ctrl+Space). Своё состояние, а не окно:
    /// хрома у неё нет и живёт она поверх всего, как меню «Пуск».
    ai_panel_open: bool,
    /// Строка ввода панели — отдельна от `user_input`, чтобы запрос из панели
    /// не перехватывался строкой терминала.
    ai_panel_input: String,
    /// Панель только что открылась — просим фокус в её поле (тот же приём,
    /// что `focus_input_pending` у терминала).
    ai_panel_focus_pending: bool,
    /// Прикреплять ли к запросу контекст (путь «Файлов» / заметки).
    ai_panel_ctx: bool,
    /// Последняя ошибка запуска системного обработчика (ссылка/файл не
    /// открылись). Живёт отдельно от чата: писать туда во время стрима
    /// перетёр бы маркер превью.
    open_err: String,
    /// Очередь всплывающих уведомлений — рисуются в конце `update()` и гаснут
    /// сами (см. `draw_toasts`).
    toasts: Vec<Toast>,
    /// Фоновая телеметрия и история загрузки CPU для графика.
    metrics_link: Arc<Mutex<SystemMetrics>>,
    cpu_history: VecDeque<f32>,
    /// Шелл: слеш-команды, диалог с моделью, выполнение действий ИИ.
    shell: VanguardShell,
    /// Все окна приложения одной группой — панель задач и иконки перебирают их
    /// через `WindowId::ALL`, поэтому раньше пришлось держать `window_ref(i)` и
    /// константу `TASKBAR_WINDOWS`, которые легко рассинхронизировать.
    windows: VanguardWindows,
    /// Состояние окон: Блокнот, Матрица, Очиститель (текст, капли, таймер).
    notes_text: String,
    /// Заметки менялись с последней записи на диск (автосейв в `update()`).
    notes_dirty: bool,
    matrix_drops: Vec<i32>,
    matrix_symbols: Vec<&'static str>,
    cleaner_state: CleanerState,
    cleaner_timer: Option<Instant>,
    // 🗂 Проводник скриптов: выбранный файл и его содержимое (читается с диска по клику).
    // explorer_status живёт отдельно от ai_text_area намеренно: писать в чат из окна нельзя,
    // пока там идёт стрим — маркер в check_ai_stream перезаписал бы этот текст.
    explorer_sel: Option<String>,
    explorer_code: String,
    explorer_status: String,
    // 🗂 Проводник «Файлы»: настоящая файловая система через IPC-ядро.
    // Отдельно от explorer_* выше — те рисуют плоский список vanguard_gen_*.py,
    // это — все диски машины с колонками и редактором.
    fs: FsExplorer,
    // 📊 «Таблица» — «Кофис», этап 1: лист с формулами, CSV/XLSX. Движок формул
    // в lib (`core::formula`), само окно — дочерний модуль `app/sheets.rs`.
    sheets: Sheets,
    // 📄 «Документ» — «Кофис», этап 2: текст с markdown-подмножеством, DOCX.
    // Движок в lib (`core::doc`), окно — дочерний модуль `app/document.rs`.
    document: Document,
    // 🧬 Самообучение (окно Neural Trainer): HF-модель для дообучения, счётчик
    // реплик в журнале диалогов, текстовый статус и флаг «тренировка идёт».
    trainer_hf_model: String,
    trainer_count: usize,
    trainer_status: String,
    trainer_running: Arc<AtomicBool>,
    // ⌨️ История команд строки ввода (↑/↓) — переехала сюда из Desktop вместе
    // с терминалом, ставшим обычным окном.
    cmd_history: Vec<String>,
    cmd_hist_pos: Option<usize>,
    // Просьба поставить фокус в строку ввода: TextEdit живёт в окне терминала,
    // поэтому фокус запрашиваем после создания виджета, а не по хоткею напрямую.
    focus_input_pending: bool,
    // Реестр скриптов для «Рекомендуется» меню «Пуск»; обновляется в update(),
    // пока меню открыто (glob на каждый кадр был бы лишней работой).
    recent_scripts: Vec<(String, String)>,
    // Лаунчер: выбор в списке приложений, строка статуса и подтверждение
    // удаления (второй клик — как ✕ Удалить в проводнике).
    apps_sel: Option<String>,
    apps_confirm: Option<String>,
    apps_status: String,
    // Установленные приложения (id, имя, глиф) для «Все приложения» меню «Пуск»;
    // пересчитываются только пока меню открыто — там же и recent_scripts.
    apps_menu: Vec<(String, String, String)>,
    // Диспетчер устройств: опрос Get-PnPDevice идёт в ядре и в фоне (fs_spawn-
    // принцип), здесь — готовый список, статус и приём канала; drain — в update().
    devices: Vec<DeviceEntry>,
    devices_status: String,
    devices_pending: Option<Receiver<Result<DeviceView, String>>>,
    /// Виртуальные драйверы для секции управления — приходят тем же ответом,
    /// что и дерево (DeviceView), отдельного запроса не требуется.
    device_drivers: Vec<VirtualDriver>,
    // 🌐 Окно «Сеть»: адаптеры и Wi-Fi-эфир из ядра — тот же fs_spawn-принцип,
    // что у диспетчера (опрос при первом открытии и по кнопке, drain — в update()).
    nets: Vec<NetAdapter>,
    wifi: Vec<NetWifi>,
    /// Есть ли Wi-Fi-аппаратура вообще: без этого пустой `wifi` ничего не
    /// значит — «интерфейса нет» и «эфир пуст» разные состояния.
    wifi_hw: bool,
    net_status: String,
    net_pending: Option<Receiver<Result<NetView, String>>>,
    /// Приём ответа на вкл/выкл адаптера (SetAdapter): отдельный канал от
    /// опроса — действие может ждать UAC, пока опрос уже готов ответить.
    net_act_pending: Option<Receiver<Result<String, String>>>,
    /// Диагностика (ping/tracert/nslookup): панель с последним результатом
    /// и приём её фонового прогона.
    net_diag_text: String,
    net_diag_pending: Option<Receiver<Result<String, String>>>,
    // 🌍 Индикатор интернета в трее: обновляет фоновый TCP-пробник из new().
    net_online: Arc<AtomicBool>,
    // 📈 Живые скорости сети из телеметрии оболочки: снапшот `net_rates` по
    // номеру тика + хвост суммарных байт/с для графика в окне «Сеть».
    net_rates: Vec<NetRate>,
    net_hist: VecDeque<(f64, f64)>,
    net_hist_tick: u64,
    /// Рабочий стол: раскладка иконок, контекстное меню и прочее собственное
    /// состояние. Всё, что рисуется на CentralPanel после заставки, живёт в desktop.rs.
    desktop: Desktop,
    // 💚 Онлайн ли бэкенд ИИ: обновляет фоновый TCP-пробник из new(), здесь только читаем
    backend_alive: Arc<AtomicBool>,
    // Кэш конфига бэкенда для статус-строки: env читаем один раз при старте, а не каждый кадр
    ai_model_name: String,
    ai_endpoint: String,
    // ⚙️ Окно «Настройки»: бэкенд ИИ и автозапуск Ollama. Применение — через env,
    // см. src/settings.rs: spawn_ai_request читает окружение на каждый запрос.
    settings: AppSettings,
    // Строка обратной связи внутри окна (запись файла, запуск демона) — как
    // explorer_status/trainer_status: писать в чат из окна нельзя, пока идёт стрим.
    settings_status: String,
    /// События фонового потока ИИ; дренажится каждый кадр в `check_ai_stream`.
    ai_channel_rx: Receiver<AiEvent>,
    /// Пока `true`, новый запрос не принимается (сбрасывается по Finished/Error/Cancelled).
    is_ai_streaming: bool,
    // Длина ai_text_area на момент начала стриминга: показанный превью-участок по
    // готовности ответа заменяется финальным результатом, а не дублируется.
    ai_stream_marker: Option<usize>,
    /// ⏹ Флаг остановки текущего генерирования: пишется кнопкой «Стоп» и Esc,
    /// читается потоком `ai_core` на границе чанков (`stream_sse`). Разблокирует
    /// терминал только событие `AiEvent::Cancelled` — см. `request_ai_stop`.
    ai_cancel: Arc<AtomicBool>,
    /// Стоп запрошен, но `Cancelled` ещё не пришёл: пока `true`, повторный
    /// Esc/кнопка молчит (иначе один стоп долетал бы до следующего стрима).
    ai_stop_pending: bool,
    /// Хвост трейсбека упавшего авто-запущенного скрипта, ждущий авто-почина.
    /// `Some` = скрипт упал и есть лимит попыток; откладываем отправку, пока
    /// не завершится текущий стрим (`Executed` приходит из фонового потока и
    /// может обгонять `Finished`) и пока пользователь не нажал Esc.
    repair_pending: Option<String>,
    /// Сколько авто-повторов уже израсходовано в рамках одного пользовательского
    /// запроса. Сбрасывается при каждом новом вводе (см. `send_ai_query`), а не
    /// по Finished — иначе лимит никогда бы не срабатывал.
    repair_attempts: u8,
    pub ai_event_tx: Sender<AiEvent>,
}


impl VanguardOSApp {
    pub fn new(cc: &eframe::CreationContext<'_>, metrics: Arc<Mutex<SystemMetrics>>) -> Self {
        let mut visuals = egui::Visuals::dark();
        // Палитра Windows 11 dark: окна #202020, рамка #3A3A3A, акцент #0078D4.
        // Красные акценты Vanguard OS остаются там, где их рисует код приложения
        // (терминал, графики, лого), а не здесь.
        visuals.panel_fill = egui::Color32::from_rgb(15, 17, 24);   // подложка под обоями
        visuals.window_fill = egui::Color32::from_rgb(32, 32, 32);
        visuals.window_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(58, 58, 58));
        visuals.window_rounding = egui::Rounding::same(8.0);
        visuals.menu_rounding = egui::Rounding::same(6.0);
        visuals.popup_shadow = egui::epaint::Shadow {
            offset: [0.0, 8.0].into(),
            blur: 24.0,
            spread: 0.0,
            color: egui::Color32::from_black_alpha(120),
        };
        visuals.extreme_bg_color = egui::Color32::from_rgb(42, 42, 46);   // поля ввода
        visuals.faint_bg_color = egui::Color32::from_rgb(38, 38, 42);
        visuals.code_bg_color = egui::Color32::from_rgb(24, 24, 28);
        visuals.selection.bg_fill = egui::Color32::from_rgb(0, 120, 212);
        visuals.hyperlink_color = egui::Color32::from_rgb(77, 166, 255);
        for w in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
        ] {
            w.rounding = egui::Rounding::same(4.0);
        }
        visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(58, 58, 62);
        visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(74, 74, 80);
        visuals.widgets.active.bg_fill = egui::Color32::from_rgb(0, 120, 212);
        cc.egui_ctx.set_visuals(visuals);

        // Windows-шрифты: Segoe UI (интерфейс) и Consolas (терминал). Если файлов
        // нет (не Windows) — остаются шрифты egui, приложение не падает.
        // NB: `FontData::from_owned` уже возвращает FontData — раньше здесь стоял
        // лишний `.into()`, который clippy помечал как useless_conversion.
        let mut fonts = egui::FontDefinitions::default();
        if let Ok(bytes) = std::fs::read("C:\\Windows\\Fonts\\segoeui.ttf") {
            fonts.font_data.insert("segoe".to_string(), egui::FontData::from_owned(bytes));
            fonts.families.get_mut(&egui::FontFamily::Proportional).unwrap().insert(0, "segoe".to_string());
        }
        // Segoe UI Symbol: ✎ ❯ ⚙ ▦ и прочие знаки интерфейса, которых нет в
        // самом Segoe UI. Стоит сразу после него в цепочке подстановки.
        if let Ok(bytes) = std::fs::read("C:\\Windows\\Fonts\\seguisym.ttf") {
            fonts.font_data.insert("seguisym".to_string(), egui::FontData::from_owned(bytes));
            fonts.families.get_mut(&egui::FontFamily::Proportional).unwrap().insert(1, "seguisym".to_string());
        }
        let mono_path = ["C:\\Windows\\Fonts\\consola.ttf", "C:\\Windows\\Fonts\\CascadiaMono.ttf"]
            .into_iter()
            .find(|p| std::fs::metadata(p).is_ok());
        if let Some(path) = mono_path {
            if let Ok(bytes) = std::fs::read(path) {
                fonts.font_data.insert("winmono".to_string(), egui::FontData::from_owned(bytes));
                fonts.families.get_mut(&egui::FontFamily::Monospace).unwrap().insert(0, "winmono".to_string());
            }
        }
        // «Жирное» семейство для окна «Документ» (Кофис, этап 2). У egui 0.28
        // в TextFormat есть только `italics` — жирность реализуется отдельной
        // гарнитурой, на которую ссылается FontFamily::Name.
        //
        // ЛОВУШКА, из-за которой этот блок есть: непривязанный FontFamily::Name
        // не даёт «тихий фолбэк», а ПАДАЕТ (epaint/fonts.rs:633 — «is not bound
        // to any fonts»). Поэтому семейство собирается всегда, а не «только
        // если нашёлся жирный шрифт»; ниже — цепочка фолбэков на уже
        // загруженные шрифты.
        let mut strong_fonts: Vec<String> = Vec::new();
        let bold_path = ["C:\\Windows\\Fonts\\segoeuib.ttf", "C:\\Windows\\Fonts\\seguibld.ttf"]
            .into_iter()
            .find(|p| std::fs::metadata(p).is_ok());
        if let Some(path) = bold_path {
            if let Ok(bytes) = std::fs::read(path) {
                fonts.font_data.insert("segoeb".to_string(), egui::FontData::from_owned(bytes));
                strong_fonts.push("segoeb".to_string());
            }
        }
        if strong_fonts.is_empty() {
            // Жирного шрифта нет (не Windows / файл не прочитался): берём
            // обычный Segoe, а он — шрифт egui по умолчанию. Текст останется
            // читаемым, просто «жирность» не отличится.
            if fonts.font_data.contains_key("segoe") {
                strong_fonts.push("segoe".to_string());
            } else {
                strong_fonts.push("Ubuntu-Light".to_string());
            }
        }
        fonts.families.insert(egui::FontFamily::Name("strong".into()), strong_fonts);
        cc.egui_ctx.set_fonts(fonts);

        let mut cpu_hist = VecDeque::with_capacity(20);
        for _ in 0..20 { cpu_hist.push_back(0.0); }

        // Канал событий ИИ: фоновый поток шлёт сюда Delta/Finished/Error,
        // а чат читает их каждый кадр в check_ai_stream.
        let (ai_event_tx, ai_event_rx) = mpsc::channel::<AiEvent>();

        // Шелл создаётся до сборки структуры: его счётчик bg_tasks нужен и
        // проводнику «Файлы» — там свой Arc, но именно на этот же атом.
        let shell = VanguardShell::new();
        let fs_bg = Arc::clone(&shell.bg_tasks);

        let mut app = Self {
            win_w: BASE_W, win_h: BASE_H, cx: BASE_CX, cy: BASE_CY,
            boot_stage: BootStage::BarLoading, progress: 0.0, angle: 0.0,
            user_glitch_trigger: false, particles: Vec::new(),
            current_dx: 0.0, current_dy: 0.0, current_logo_color: egui::Color32::WHITE, is_glitching_now: false,
            system_logs: vec![
                ">> INITIALIZING VANGUARD MICROKERNEL...", ">> CHECKING CPU CORES... 8/8 ONLINE [V_HYPER_MODE ENABLED]",
                ">> MOUNTING ENCRYPTED FILE SYSTEM (ZFS_SUVEREIGN_STORAGE)...", ">> BYPASSING MICROSOFT TELEMETRY BLOCKS... SUCCESS",
                ">> DETECTING GRAPHICS ADAPTER... NVIDIA CUDA CORES ACTIVE", ">> LOADING LOCAL AI MODULE: QWEN3.5 HYBRID (9B NEURAL CORE)...",
                ">> ALLOCATING 6.6GB VRAM FOR ON-DEVICE LINGUISTIC AGENT...", ">> AI CORE COUPLING... 100% STABLE",
                ">> SECURING NETWORK INFRASTRUCTURE (SEVERSK_GATE_V2)...", ">> VANGUARD ENVIRONMENT INITIALIZED SUCCESSFULLY.",
            ],
            log_lines: Vec::new(), current_log_index: 0, user_input: String::new(),
            ai_text_area: String::from("VANGUARD CORE: Awaiting input command...\n"),
            // Панель ИИ (Ctrl+Space): по умолчанию закрыта, с прикреплением контекста.
            ai_panel_open: false,
            ai_panel_input: String::new(),
            ai_panel_focus_pending: false,
            ai_panel_ctx: true,
            open_err: String::new(),
            toasts: Vec::new(),
            metrics_link: metrics, cpu_history: cpu_hist, shell,
            windows: VanguardWindows::new(),
            explorer_sel: None,
            explorer_code: String::new(),
            fs: FsExplorer::new(fs_bg),
            sheets: Sheets::new(),
            document: Document::new(),
            explorer_status: String::from("Выберите скрипт из списка слева."),
            // 🧬 Самообучение: модель по умолчанию — та же, что в Ollama, но в
            // формате HuggingFace; переопределяется env VANGUARD_TRAIN_HF_MODEL
            // или полем в окне Trainer.
            trainer_hf_model: std::env::var("VANGUARD_TRAIN_HF_MODEL")
                .unwrap_or_else(|_| String::from("Qwen/Qwen3.5-9B")),
            trainer_count: vanguard_os_lib::core::shell::count_dialogue_lines(),
            trainer_status: String::from("Готов к тренировке."),
            trainer_running: Arc::new(AtomicBool::new(false)),
            cmd_history: Vec::new(),
            cmd_hist_pos: None,
            focus_input_pending: false,
            recent_scripts: Vec::new(),
            apps_sel: None,
            apps_confirm: None,
            apps_status: String::new(),
            apps_menu: Vec::new(),
            devices: Vec::new(),
            devices_status: String::new(),
            devices_pending: None,
            device_drivers: Vec::new(),
            nets: Vec::new(),
            wifi: Vec::new(),
            wifi_hw: false,
            net_status: String::new(),
            net_pending: None,
            net_act_pending: None,
            net_diag_text: String::new(),
            net_diag_pending: None,
            net_online: Arc::new(AtomicBool::new(false)),
            net_rates: Vec::new(),
            net_hist: VecDeque::new(),
            net_hist_tick: 0,
            desktop: Desktop::new(),
            backend_alive: Arc::new(AtomicBool::new(false)),
            ai_model_name: configured_model(),
            ai_endpoint: configured_url(),
            settings: AppSettings::load(),
            settings_status: String::new(),
            // Заметки переживают перезапуск: при отсутствии файла — прежний заголовок.
            notes_text: std::fs::read_to_string(NOTES_FILE)
                .unwrap_or_else(|_| String::from("# VANGUARD OS USER NOTES\n# Write your code architecture here...\n\n")),
            notes_dirty: false,
            matrix_drops: vec![0; 15], matrix_symbols: vec!["0", "1", "X", "V", "A", "N", "G", "U", "A", "R", "D"],
            cleaner_state: CleanerState::Idle, cleaner_timer: None,

            ai_channel_rx: ai_event_rx,
            is_ai_streaming: false,
            ai_stream_marker: None,
            ai_cancel: Arc::new(AtomicBool::new(false)),
            ai_stop_pending: false,
            repair_pending: None,
            repair_attempts: 0,
            ai_event_tx,
        };
        // Логи фоновых задач (/run) показываем в GUI-чате, а не в консоли
        let log_tx = app.ai_event_tx.clone();
        app.shell.log_tx = Some(log_tx);

        // Терминал открывается сразу — раньше он жил прямо на столе, а с оконным
        // хромом стал обычным приложением. Позиция детерминированная, не случайная.
        app.windows.terminal.is_open = true;
        app.windows.terminal.default_pos = egui::pos2(380.0, 56.0);

        // ⚙️ Настройки вступают в силу до первого запроса ИИ: set_var здесь
        // достаточен, потому что spawn_ai_request читает env на каждый вызов.
        // Файл победил env — поэтому и статус-строку бэкенда перечитываем.
        app.settings.apply_to_env();
        app.ai_model_name = app.settings.model.clone();

        // 💚 Автозапуск демона Ollama: без него любой запрос ИИ падает с
        // os error 10061, а Ollama на этой машине не входит в автозагрузку.
        // Порт проверяем один раз, на старте — это не кадр egui, сеть тут уместна.
        if app.settings.ollama_autostart && !settings::ollama_listening() {
            match settings::spawn_ollama() {
                Ok(()) => app.ai_text_area.push_str(">> OLLAMA: автозапуск демона…\n"),
                Err(e) => app
                    .ai_text_area
                    .push_str(&format!(">> OLLAMA: автозапуск не удался: {}\n", e)),
            }
        }

        // 💚 Пробник бэкенда ИИ: TCP-коннект к host:port раз в 2 с. Статус-строка стола
        // показывает ONLINE/OFFLINE, поэтому нужен живой признак — но проверять его прямо
        // в кадре нельзя (DNS + connect оборвали бы egui-фрейм), потому поток свой, а
        // результат кладёт в AtomicBool. Первый коннект отрабатывает почти сразу.
        let (host, port) = endpoint_host_port(&configured_url());
        let alive = Arc::clone(&app.backend_alive);
        std::thread::spawn(move || loop {
            let mut ok = false;
            if let Ok(addrs) = (host.as_str(), port).to_socket_addrs() {
                for addr in addrs {
                    if TcpStream::connect_timeout(&addr, Duration::from_millis(700)).is_ok() {
                        ok = true;
                        break;
                    }
                }
            }
            alive.store(ok, Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(2));
        });

        // 🌍 Пробник интернета: TCP-коннект к публичным anycast-DNS без единого
        // DNS-запроса — резолвер самая частая точка отказа, а нужен признак
        // «выход в сеть вообще есть». Два адреса подряд: если первый
        // перехвачен провайдером, второй ещё шанс. Свой поток, как у пробника
        // бэкенда: кадр egui сеть не должна держать.
        let net = Arc::clone(&app.net_online);
        std::thread::spawn(move || loop {
            const PROBES: [&str; 2] = ["1.1.1.1:443", "8.8.8.8:443"];
            let ok = PROBES.iter().any(|p| {
                p.parse::<std::net::SocketAddr>()
                    .map(|a| TcpStream::connect_timeout(&a, Duration::from_millis(1500)).is_ok())
                    .unwrap_or(false)
            });
            net.store(ok, Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(5));
        });
        app
    }

    fn init_explosion_particles(&mut self) {
        let mut rng = rand::thread_rng();
        self.particles.clear();
        for _ in 0..100 {
            let angle: f32 = rng.gen_range(0.0..std::f32::consts::TAU);
            let speed: f32 = rng.gen_range(3.0..9.0);
            self.particles.push(Particle { x: self.cx, y: self.cy, vx: angle.cos() * speed, vy: angle.sin() * speed, life: rng.gen_range(10.0..25.0) });
        }
    }

    pub fn handle_boot_input(&mut self, ctx: &egui::Context) {
        ctx.input(|i| {
            // Esc — пропуск заставки целиком. Её приходится смотреть на каждом
            // запуске, а без подсказки экран "PRESS ANY KEY" выглядит как зависание.
            if self.boot_stage != BootStage::Desktop && i.key_pressed(egui::Key::Escape) {
                self.boot_stage = BootStage::Desktop;
            }
            if !i.keys_down.is_empty()
                && (self.boot_stage == BootStage::BarLoading || self.boot_stage == BootStage::KernelLogs) { self.user_glitch_trigger = true; }
            if self.boot_stage == BootStage::Ready && (i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space) || !i.keys_down.is_empty()) {
                self.boot_stage = BootStage::Explosion;
                self.init_explosion_particles();
            }
        });
    }

    pub fn step_boot_logic(&mut self) {
        if self.boot_stage == BootStage::Desktop { return; }
        let mut rng = rand::thread_rng();
        self.is_glitching_now = if self.user_glitch_trigger { rng.gen_bool(0.45) } else { rng.gen_bool(0.07) };
        self.user_glitch_trigger = false;

        self.current_dx = if self.is_glitching_now { rng.gen_range(-25.0..25.0) } else { 0.0 };
        self.current_dy = if self.is_glitching_now { rng.gen_range(-8.0..8.0) } else { 0.0 };
        self.current_logo_color = if self.is_glitching_now {
            match rng.gen_range(0..3) {
                0 => egui::Color32::WHITE, 1 => egui::Color32::from_rgb(255, 0, 0), _ => egui::Color32::from_rgb(20, 20, 20)
            }
        } else { egui::Color32::WHITE };

        match self.boot_stage {
            BootStage::BarLoading => {
                if self.progress < 100.0 { self.progress += 2.0; } else { self.boot_stage = BootStage::KernelLogs; }
                self.angle += 0.15;
            }
            BootStage::KernelLogs => {
                self.angle += 0.15;
                if rng.gen_bool(0.4) && self.current_log_index < self.system_logs.len() {
                    self.log_lines.push(self.system_logs[self.current_log_index].to_string());
                    self.current_log_index += 1;
                    if self.log_lines.len() > 4 { self.log_lines.remove(0); }
                }
                if self.current_log_index >= self.system_logs.len() { self.boot_stage = BootStage::Ready; }
            }
            BootStage::Explosion => {
                let mut active_particles = false;
                for p in &mut self.particles {
                    if p.life > 0.0 { active_particles = true; p.x += p.vx; p.y += p.vy; p.life -= 0.45; }
                }
                if !active_particles { self.boot_stage = BootStage::Desktop; }
            }
            _ => {}
        }
    }

    pub fn draw_boot_screen(&self, painter: &egui::Painter) {
        let cx = self.cx; let cy = self.cy; let dx = self.current_dx; let dy = self.current_dy; let logo_color = self.current_logo_color;

        // Подсказка о пропуске — на стадиях загрузки; у Ready строка своя.
        if self.boot_stage == BootStage::BarLoading || self.boot_stage == BootStage::KernelLogs {
            painter.text(egui::pos2(cx, cy + 365.0), egui::Align2::CENTER_CENTER, "[ ESC — SKIP ]", egui::FontId::monospace(10.0), egui::Color32::from_rgb(85, 85, 85));
        }

        if self.boot_stage != BootStage::Explosion {
            painter.add(egui::Shape::convex_polygon(vec![egui::pos2(cx - 50.0 + dx, cy - 60.0 + dy), egui::pos2(cx - 25.0 + dx, cy - 60.0 + dy), egui::pos2(cx - 5.0 + dx, cy + 10.0 + dy), egui::pos2(cx - 30.0 + dx, cy + 10.0 + dy)], logo_color, egui::Stroke::NONE));
            painter.add(egui::Shape::convex_polygon(vec![egui::pos2(cx - 30.0 + dx, cy + 15.0 + dy), egui::pos2(cx - 5.0 + dx, cy + 15.0 + dy), egui::pos2(cx + dx, cy + 30.0 + dy), egui::pos2(cx - 25.0 + dx, cy + 30.0 + dy)], logo_color, egui::Stroke::NONE));
            painter.add(egui::Shape::convex_polygon(vec![egui::pos2(cx + 25.0 + dx, cy - 60.0 + dy), egui::pos2(cx + 50.0 + dx, cy - 60.0 + dy), egui::pos2(cx + 30.0 + dx, cy + 10.0 + dy), egui::pos2(cx + 5.0 + dx, cy + 10.0 + dy)], logo_color, egui::Stroke::NONE));
            painter.add(egui::Shape::convex_polygon(vec![egui::pos2(cx + 5.0 + dx, cy + 15.0 + dy), egui::pos2(cx + 30.0 + dx, cy + 15.0 + dy), egui::pos2(cx + 25.0 + dx, cy + 30.0 + dy), egui::pos2(cx + dx, cy + 30.0 + dy)], logo_color, egui::Stroke::NONE));

            let mut rng = rand::thread_rng();
            let radius = if self.is_glitching_now { 75.0 + rng.gen_range(-20.0..20.0) } else { 75.0 };
            let mut points = Vec::with_capacity(3);
            for i in 0..3 {
                let local_angle = self.angle + (i as f32 * (2.0 * std::f32::consts::PI / 3.0));
                points.push(egui::pos2(cx + radius * local_angle.cos(), cy + 5.0 + radius * local_angle.sin()));
            }
            let orb_color = if self.is_glitching_now && rng.gen_bool(0.5) { egui::Color32::WHITE } else { egui::Color32::from_rgb(255, 0, 0) };
            painter.add(egui::Shape::convex_polygon(points, egui::Color32::TRANSPARENT, egui::Stroke::new(3.0_f32, orb_color)));

            let text_dx = if self.is_glitching_now { rng.gen_range(-10.0..10.0) } else { 0.0 };
            painter.text(egui::pos2(cx + text_dx, cy + 220.0), egui::Align2::CENTER_CENTER, "VANGUARD", egui::FontId::monospace(64.0), egui::Color32::WHITE);
        }

        match self.boot_stage {
            BootStage::BarLoading => {
                let bar_width = 400.0;
                let bx1 = cx - bar_width / 2.0;
                let by1 = cy + 300.0;
                let bx2 = cx + bar_width / 2.0;
                let by2 = by1 + 6.0;

                painter.rect_filled(egui::Rect::from_min_max(egui::pos2(bx1, by1), egui::pos2(bx2, by2)), 0.0, egui::Color32::from_rgb(34, 34, 34));
                let fill_width = (bar_width * self.progress) / 100.0;

                if fill_width > 0.0 {
                    painter.rect_filled(egui::Rect::from_min_max(egui::pos2(bx1, by1), egui::pos2(bx1 + fill_width, by2)), 0.0, egui::Color32::from_rgb(255, 0, 0));
                }

                painter.text(egui::pos2(cx, cy + 340.0), egui::Align2::CENTER_CENTER, format!(">> INITIATING BOOT SEQUENCE... {:.0}%", self.progress), egui::FontId::monospace(12.0), egui::Color32::from_rgb(255, 0, 0));
            }
            BootStage::KernelLogs => {
                let start_y = cy + 290.0;
                for (i, line) in self.log_lines.iter().enumerate() {
                    let color = if i == self.log_lines.len() - 1 {
                        egui::Color32::from_rgb(255, 0, 0)
                    } else {
                        egui::Color32::from_rgb(85, 0, 0)
                    };
                    painter.text(egui::pos2(cx, start_y + (i as f32 * 22.0)), egui::Align2::CENTER_CENTER, line, egui::FontId::monospace(11.0), color);
                }
            }
            BootStage::Ready => {
                painter.text(egui::pos2(cx, cy + 310.0), egui::Align2::CENTER_CENTER, ">> VANGUARD CORE IS FULLY ARMED", egui::FontId::monospace(14.0), egui::Color32::WHITE);
                let prompt_color = if rand::thread_rng().gen_bool(0.6) { egui::Color32::from_rgb(255, 0, 0) } else { egui::Color32::TRANSPARENT };
                painter.text(egui::pos2(cx, cy + 350.0), egui::Align2::CENTER_CENTER, "[ PRESS ANY KEY TO ENTER ENVIRONMENT · ESC — SKIP ]", egui::FontId::monospace(12.0), prompt_color);
            }
            BootStage::Explosion => {
                for p in &self.particles {
                    if p.life > 0.0 {
                        painter.circle_filled(egui::pos2(p.x, p.y), p.life / 2.0, egui::Color32::from_rgb(255, 0, 0));
                    }
                }
            }
            _ => {}
        }
    }

    /// Исполняет намерение, возвращённое столом (desktop.rs). Стол сам не трогает
    /// ни шелл, ни чат, ни окна — он лишь перечисляет, что сделать, а здесь это
    /// выполняется. Так раскладка не тянет за собой `&mut self` целиком и не
    /// дралась бы с borrow-checker'ом о заимствование нескольких полей сразу.
    fn apply_desktop_intent(&mut self, intent: DesktopIntent, _ctx: &egui::Context) {
        match intent {
            DesktopIntent::FocusInput => {
                // Терминал — обычное окно: сначала раскрываем его, а фокус
                // попросим в draw_terminal_window, когда поле будет создано.
                self.windows.open(WindowId::Terminal);
                self.focus_input_pending = true;
            }
            DesktopIntent::RunCommand(cmd) => self.run_shell_command(&cmd),
            // «Все приложения» → запуск отдельным процессом; ошибка — в чат,
            // успех — тостом (окно Лаунчера в этот момент может быть закрыто).
            DesktopIntent::LaunchApp(id) => match self.launch_installed_app(&id) {
                Ok(msg) => self.toast(msg),
                Err(e) => self
                    .ai_text_area
                    .push_str(&format!(">> LAUNCH FAILED: {}\n", e)),
            },
            // Браузер (стадия 1): системный браузер на localhost:8787; сервер
            // FastAPI поднимает сама оболочка при первом открытии.
            DesktopIntent::OpenBrowser => self.browser_open(),
            DesktopIntent::ClearChat => self.clear_chat(),
            DesktopIntent::OpenWindow(id) => self.windows.open(id),
            DesktopIntent::ToggleWindowMinimized(id) => {
                // Кнопка панели задач — это и «свернуть/развернуть» открытое
                // окно, и «запустить» закрытое: раньше здесь переключался
                // только minimized, поэтому по закрытым приложениям (а это
                // почти все кнопки) клик не делал ничего вовсе.
                let just_opened = {
                    let w = self.windows.get_mut(id);
                    if w.is_open {
                        w.minimized = !w.minimized;
                        false
                    } else {
                        w.is_open = true;
                        w.minimized = false;
                        true
                    }
                };
                // Запущенный из панели задач терминал получает фокус в строке
                // ввода — так же, как его иконка на столе и пункт «Пуска».
                if just_opened && id == WindowId::Terminal {
                    self.focus_input_pending = true;
                }
            }
            DesktopIntent::MinimizeAll => {
                for wid in WindowId::ALL {
                    self.windows.get_mut(wid).minimized = true;
                }
            }
            // Панель ИИ — своё состояние приложения, поэтому стол лишь просит
            // её открыть; сам запрос панель собирает и шлёт сама.
            DesktopIntent::AskAi => self.open_ai_panel(String::new()),
        }
    }

    /// Прогоняет слеш-команду через шелл и кладёт её вывод в чат. Это то же, что делает
    /// send_ai_query, но без строки приглашения и без стриминга — контекстное меню и
    /// проводник шлют сюда только команды, возвращающие DisplayOutput.
    fn run_shell_command(&mut self, cmd: &str) {
        // `/run` уходит в ядро (IPC): скрипт крутится в отдельном процессе,
        // лог приходит потоком в чат. Остальные команды — локальный шелл.
        if self.try_core_run(cmd) {
            return;
        }
        let action = self.shell.handle_command(cmd);
        self.apply_shell_command(action);
    }

    /// `/run <id>` исполняет ядро — отдельный процесс `vanguard_core.exe`, куда
    /// оболочка ушла по IPC. Оболочка только печатает строку инициации (как это
    /// делал шелл) и держит `bg_tasks`, пока лог не дотечёт токеном в чат.
    /// Возвращает false для всего, что не `/run <id>` — такое ведёт себя локально.
    fn try_core_run(&mut self, cmd: &str) -> bool {
        // split_whitespace сам пропускает пустые символы по краям — trim() был лишним
        // (clippy: redundant_trim_before_splits).
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        if parts.len() < 2 || !parts[0].eq_ignore_ascii_case("/run") {
            return false;
        }
        let id = parts[1..].join(" ");
        // В точности строка, которую раньше вернул DisplayOutput (он добавлял
        // второй \n через apply_shell_command) — раскладка чата не меняется.
        self.ai_text_area
            .push_str(&format!(">> INITIATING BACKGROUND TASK FOR APP ID: {}...\n\n", id));

        let tx = self.ai_event_tx.clone();
        let bg = Arc::clone(&self.shell.bg_tasks);
        bg.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            let request = serde_json::to_string(&Request::RunScript { id: id.clone() })
                .unwrap_or_default();
            let reply = crate::ipc_client::call(&request);
            if reply.ok {
                if !reply.text.is_empty() {
                    let _ = tx.send(AiEvent::Token(reply.text));
                }
            } else {
                // Ядро не поднялось (не собран vanguard_core.exe?) — запускаем
                // локально, чтобы /run не сдох совсем; причина тоже в чате.
                let _ = tx.send(AiEvent::Token(format!(
                    "{}\n>> Ядро недоступно — скрипт выполнен локально.\n",
                    reply.text
                )));
                let log = vanguard_os_lib::core::executor::VanguardExecutor::execute_script(&id);
                let _ = tx.send(AiEvent::Token(format!("\n{}\n", log)));
            }
            bg.fetch_sub(1, Ordering::SeqCst);
        });
        true
    }

    /// Общая судьба не-AI действий шелла: вывод — в чат, выход — завершение процесса.
    /// `AiStreamAllowed` здесь не обрабатывается: стрим запускает только send_ai_query.
    fn apply_shell_command(&mut self, action: ShellAction) {
        match action {
            ShellAction::SystemExit => {
                self.ai_text_area.push_str(">> SHUTTING DOWN INFRASTRUCTURE... BYE.\n");
                std::process::exit(0);
            }
            ShellAction::DisplayOutput(text) => self.ai_text_area.push_str(&format!("{}\n", text)),
            // Терминальный `cls`: тот же путь, что Ctrl+L и пункт меню стола.
            ShellAction::ClearChat => self.clear_chat(),
            ShellAction::OpenPath(target) => self.open_target(&target),
            ShellAction::Elevate(target) => self.elevate_target(&target),
            ShellAction::AiStreamAllowed => {}
        }
    }

    /// `start <цель>`: установленное приложение (по id или имени) запускаем,
    /// системные приложения Windows — через C#-мост (`start aumid:`/`start clsid:`),
    /// URL/путь открываем средствами системы — относительный путь берём от
    /// текущего каталога терминала.
    fn open_target(&mut self, target: &str) {
        if let Some(id) = target.strip_prefix("aumid:") {
            self.shell_exec_bg("aumid", id.to_string());
            return;
        }
        if let Some(guid) = target.strip_prefix("clsid:") {
            self.shell_exec_bg("clsid", guid.to_string());
            return;
        }
        if let Some(app) = apps::scan_apps("apps").into_iter().find(|a| {
            a.manifest.id.eq_ignore_ascii_case(target)
                || a.manifest.name.eq_ignore_ascii_case(target)
        }) {
            let msg = match launch_app_soft(
                &mut self.ai_text_area,
                &self.shell.bg_tasks,
                &self.shell.log_tx,
                &app,
            ) {
                Ok(AppLaunch::Pid(pid)) => {
                    format!(">> STARTED: {} (PID {})\n", app.manifest.name, pid)
                }
                // Строка «сборка в ядре…» уже в чате — вторую не пишем.
                Ok(AppLaunch::Pending) => String::new(),
                Err(e) => format!(">> START FAILED: {}\n", e),
            };
            if !msg.is_empty() {
                self.ai_text_area.push_str(&msg);
            }
            return;
        }
        let resolved = resolve_term(&self.shell.term_cwd, target);
        let msg = match sys_open(&resolved) {
            Ok(()) => format!(">> STARTED: {}\n", resolved),
            Err(e) => format!(">> START FAILED: {}\n", e),
        };
        self.ai_text_area.push_str(&msg);
    }

    /// `runas <цель>`: путь уходит в C#-мост с повышением — UAC придётся
    /// подтвердить, поэтому IPC в фоне (bg_tasks + токен в чат).
    fn elevate_target(&mut self, target: &str) {
        let resolved = resolve_term(&self.shell.term_cwd, target);
        if !resolved.contains("://") && !std::path::Path::new(&resolved).exists() {
            self.ai_text_area
                .push_str(&format!(">> RUNAS FAILED: нет такого файла: {}\n", resolved));
            return;
        }
        self.shell_exec_bg("runas", resolved);
    }

    /// Фоновый запрос C#-моста через ядро: кадр не держим — сборка хелпера ~0.6 с,
    /// а на `runas` ответ ждёт пользователя в UAC-диалоге сколько угодно.
    fn shell_exec_bg(&mut self, mode: &str, target: String) {
        let lead = match mode {
            "runas" => format!(">> UAC: {} — жду подтверждения…\n", target),
            _ => format!(">> START: {} — C#-мост в ядре…\n", target),
        };
        self.ai_text_area.push_str(&lead);
        self.shell.bg_tasks.fetch_add(1, Ordering::SeqCst);
        let log_tx = self.shell.log_tx.clone();
        let bg = Arc::clone(&self.shell.bg_tasks);
        // Потоку нужен 'static — &str из параметра не годится, копируем сразу.
        let mode = mode.to_string();
        std::thread::spawn(move || {
            let line = match core_call(&Request::ShellExec { mode, target }) {
                Ok(t) => format!("✓ vlaunch: {}\n", t.trim()),
                Err(e) => format!(">> VLAUNCH FAILED: {}\n", e),
            };
            bg_report(&log_tx, line);
            bg.fetch_sub(1, Ordering::SeqCst);
        });
    }

    /// Запуск установленного приложения по id — общий путь и для «Пуска», и для
    /// Лаунчера. Возвращает готовое сообщение для тоста: PID сразу либо строку
    /// «собираю» для C# (её итог придёт токеном в чат).
    fn launch_installed_app(&mut self, id: &str) -> Result<String, String> {
        let app = apps::scan_apps("apps")
            .into_iter()
            .find(|a| a.manifest.id == id)
            .ok_or_else(|| format!("приложение «{}» не установлено", id))?;
        let name = app.manifest.name.clone();
        match launch_app_soft(
            &mut self.ai_text_area,
            &self.shell.bg_tasks,
            &self.shell.log_tx,
            &app,
        )? {
            AppLaunch::Pid(pid) => Ok(format!("▶ Запущено: {} (PID {})", name, pid)),
            AppLaunch::Pending => Ok(format!("▶ Собираю: {} — статус придёт в чат", name)),
        }
    }

    /// Браузер (стадия 1): поднимаем локальный FastAPI-сервер, если его ещё нет,
    /// и открываем системный браузер на localhost:8787. Всё в фоне — старт
    /// uvicorn ~1 с, кадр держать нельзя. bg_tasks + токен в чат: тот же
    /// контур, что у /run.
    fn browser_open(&mut self) {
        self.ai_text_area.push_str(">> БРАУЗЕР: поднимаю localhost:8787…\n");
        self.shell.bg_tasks.fetch_add(1, Ordering::SeqCst);
        let log_tx = self.shell.log_tx.clone();
        let bg = Arc::clone(&self.shell.bg_tasks);
        std::thread::spawn(move || {
            let msg = browser_open_system();
            match log_tx {
                Some(tx) => {
                    let _ = tx.send(AiEvent::Token(msg));
                }
                None => println!("{}", msg), // дубликат фолбэка shell.rs
            }
            bg.fetch_sub(1, Ordering::SeqCst);
        });
    }

    // ─── Содержимое окон ─────────────────────────────────────────────
    // Раньше всё это жило анонимными замыканиями прямо в update(); вынесено
    // в методы, чтобы кадр читался как список шагов, а не как стена кода.

    /// 🧠 Окно ИИ-терминала: чат с моделью и строка ввода команд. Раньше это
    /// жило прямо на столе (draw_chat_and_input в desktop.rs) — с переходом на
    /// оконный хром виндовс-стиля стало обычным окном.
    fn draw_terminal_window(&mut self, ctx: &egui::Context) {
        let mut submit = false;
        // Стоп откладывается до конца замыкания: request_ai_stop требует всего
        // &mut self, а окно уже заняло self.windows.terminal (тот же приём, что у submit).
        let mut stop = false;
        self.windows.terminal.show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .id_source("ai_chat_scroll")
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut self.ai_text_area)
                            .font(egui::FontId::monospace(11.0))
                            .text_color(egui::Color32::WHITE)
                            .desired_width(f32::INFINITY)
                            .lock_focus(true),
                    );
                });
            draw_chat_links(ui, &self.ai_text_area, &mut self.open_err);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                // Стрим: вместо EXEC — «⏹ Стоп», поле ввода уже на 64 px, чтобы
                // кнопки не уехали за край окна (`available` уже учёл скроллбар).
                let slack = if self.is_ai_streaming { 134.0 } else { 70.0 };
                let input_field = ui.add(
                    egui::TextEdit::singleline(&mut self.user_input)
                        .id(egui::Id::new(INPUT_FIELD_ID))
                        .desired_width(ui.available_width() - slack)
                        .hint_text("/help, /apps или запрос к ИИ..."),
                );
                // Просьба от иконки/Enter на столе: поле уже нарисовано — фокусуем.
                if self.focus_input_pending {
                    input_field.request_focus();
                    self.focus_input_pending = false;
                }

                // История команд: ↑/↓ перебирают прошлые запросы. TextEdit в
                // singleline-режиме эти стрелки не использует, поэтому забираем их себе.
                if input_field.has_focus() {
                    let dir = ui.input(|i| {
                        if i.key_pressed(egui::Key::ArrowUp) { Some(-1i32) }
                        else if i.key_pressed(egui::Key::ArrowDown) { Some(1i32) }
                        else { None }
                    });
                    if let Some(dir) = dir {
                        walk_history(
                            &self.cmd_history,
                            &mut self.cmd_hist_pos,
                            &mut self.user_input,
                            dir,
                            ui.ctx(),
                        );
                    }
                }

                // ⏹ Во время генерации EXEC заменяется на «Стоп»: пока стоп не
                // взят, кнопка гаснет — один запрос остановки, не больше.
                if self.is_ai_streaming {
                    let (label, armed) = if self.ai_stop_pending {
                        ("⏹ …", false)
                    } else {
                        ("⏹ Стоп", true)
                    };
                    if ui.add_enabled(armed, egui::Button::new(label)).clicked() {
                        stop = true;
                    }
                } else if ui.button("EXEC").clicked() {
                    submit = true;
                }
                // Enter по-прежнему принимается и во время стрима: запрос
                // отклоняется сообщением в чате, а не молчит (как раньше).
                if input_field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
            });
        });
        if stop {
            self.request_ai_stop();
        }
        if submit {
            self.push_history(&self.user_input.clone());
            // send_ai_query сам чистит поле, эхо-строку пишет в чат и решает,
            // слеш-команда это или запрос к модели.
            self.send_ai_query();
        }
    }

    /// Поставить уведомление в очередь. Живут они шесть секунд и гаснут сами;
    /// больше трёх не держим — четвёртое вытеснило бы первое, которое человек
    /// ещё не успел прочитать.
    fn toast(&mut self, text: impl Into<String>) {
        if self.toasts.len() >= 3 {
            self.toasts.remove(0);
        }
        self.toasts.push(Toast {
            text: text.into(),
            born: std::time::Instant::now(),
        });
    }

    /// Уведомления в правом нижнем углу, над панелью задач. Сам рендер ничего
    /// не меняет, поэтому за перерисовку ради гашения отвечает
    /// `request_repaint_after` — иначе тост висел бы вечно до мышки.
    fn draw_toasts(&mut self, ctx: &egui::Context) {
        const LIFE: f64 = 6.0;
        self.toasts.retain(|t| t.born.elapsed().as_secs_f64() < LIFE);
        if self.toasts.is_empty() {
            return;
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(400));
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(
                egui::Align2::RIGHT_BOTTOM,
                egui::vec2(-12.0, -(crate::ui_window::TASKBAR_H + 12.0)),
            )
            .order(egui::Order::Foreground)
            .movable(false)
            .show(ctx, |ui| {
                for t in &self.toasts {
                    // Последняя секунда — растворение, а не исчезновение рывком.
                    let fade = (t.born.elapsed().as_secs_f64() - (LIFE - 1.0))
                        .max(0.0)
                        .clamp(0.0, 1.0);
                    let a = 1.0 - fade;
                    egui::Frame::none()
                        .fill(egui::Color32::from_rgba_unmultiplied(24, 28, 38, (230.0 * a) as u8))
                        .inner_margin(egui::Margin::same(10.0))
                        .show(ui, |ui| {
                            ui.set_max_width(300.0);
                            ui.label(
                                egui::RichText::new(t.text.as_str())
                                    .size(12.0)
                                    .color(egui::Color32::from_rgba_unmultiplied(
                                        235, 238, 245, (255.0 * a) as u8,
                                    )),
                            );
                        });
                }
            });
    }

    /// ✦ Панель ИИ справа (Copilot-стиль): та же лента чата и та же история,
    /// что у терминала, но доступна из любого окна — по Ctrl+Space, пункту ПКМ
    /// на столе или кнопке в проводнике. Отдельным окном она не стала
    /// намеренно: нет хрома, не сворачивается и живёт поверх всего — как «Пуск».
    fn draw_ai_panel(&mut self, ctx: &egui::Context) {
        // Своя горячка и своё Esc — тем же порядком, как у «Пуска» и календаря:
        // панель проверяет их сама, чтобы не сдвигать порядок ввода окон.
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::Space)) {
            self.ai_panel_open = !self.ai_panel_open;
            self.ai_panel_focus_pending = self.ai_panel_open;
        }
        if !self.ai_panel_open {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !ctx.wants_keyboard_input() {
            self.ai_panel_open = false;
            return;
        }

        let panel_w = 380.0_f32.min(self.win_w * 0.34);
        let area_h = self.win_h - crate::ui_window::TASKBAR_H;
        // Подпись контекста считаем заранее: панель внутри работает с полями
        // через &mut, а метод требует целого &self — замыкание захватило бы
        // структуру целиком и столкнулось бы с этими полями.
        let ctx_label = self.ai_context_label();
        let mut submit = false;
        // Как у терминала: request_ai_stop берёт весь &mut self, а панель ещё
        // держит свои поля в замыкании — стоп исполняем после отрисовки.
        let mut stop = false;

        egui::Area::new(egui::Id::new("ai_panel"))
            .fixed_pos(egui::pos2(self.win_w - panel_w, 0.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(20, 23, 30))
                    .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(58, 64, 78)))
                    // Явный Margin, а не голый `10.0`: у `impl Into<Margin>`
                    // числовой литерал без типа выводится в f64 и проваливается.
                    .inner_margin(egui::Margin::same(10.0))
                    .show(ui, |ui| {
                        ui.set_width(panel_w - 20.0);
                        ui.set_min_height(area_h - 20.0);

                        // ── Шапка: заголовок, признак стрима, закрытие ──
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("ИИ-ассистент").size(13.0).strong());
                            if self.is_ai_streaming {
                                ui.label(
                                    egui::RichText::new("● думаю…")
                                        .size(11.0)
                                        .color(egui::Color32::from_rgb(255, 130, 100)),
                                );
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button("✕").clicked() {
                                    self.ai_panel_open = false;
                                }
                            });
                        });

                        // ── Контекст: что прикрепится к запросу. Клик переключает ──
                        ui.horizontal(|ui| {
                            if ctx_label.is_empty() {
                                ui.label(
                                    egui::RichText::new("без контекста — спросите про файл или текст")
                                        .size(11.0)
                                        .weak(),
                                );
                            } else {
                                let mark = if self.ai_panel_ctx { "◉" } else { "○" };
                                let resp = ui
                                    .button(format!("{}  {}", mark, ctx_label))
                                    .on_hover_text(if self.ai_panel_ctx {
                                        "Контекст прикреплён к запросу. Клик — отключить."
                                    } else {
                                        "Клик — прикрепить контекст к запросу."
                                    });
                                if resp.clicked() {
                                    self.ai_panel_ctx = !self.ai_panel_ctx;
                                }
                            }
                        });
                        ui.separator();

                        // ── Лента чата: тот же буфер, что у терминала ──
                        egui::ScrollArea::vertical()
                            .id_source("ai_panel_scroll")
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(&mut self.ai_text_area)
                                        .font(egui::FontId::monospace(11.0))
                                        .text_color(egui::Color32::WHITE)
                                        .desired_width(f32::INFINITY)
                                        .lock_focus(true)
                                        // Только читать и выделять: править ленту из
                                        // панели незачем, терминал для этого остаётся.
                                        .interactive(false),
                                );
                            });
                        draw_chat_links(ui, &self.ai_text_area, &mut self.open_err);

                        ui.add_space(6.0);

                        // ── Строка запроса ──
                        ui.horizontal(|ui| {
                            let field = ui.add(
                                egui::TextEdit::singleline(&mut self.ai_panel_input)
                                    .id(egui::Id::new("ai_panel_input"))
                                    .desired_width(ui.available_width() - 54.0)
                                    .hint_text("Спросить ИИ…"),
                            );
                            // Панель только что открылась/отправилась — фокус в поле.
                            if self.ai_panel_focus_pending {
                                field.request_focus();
                                self.ai_panel_focus_pending = false;
                            }
                            // Enter в singleline фокус не теряет сам, поэтому
                            // ловим его напрямую — как кнопка EXEC у терминала.
                            if field.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                submit = true;
                            }
                            // ⏹ Пока идёт генерация, «❯» превращается в «Стоп» —
                            // как кнопка EXEC у терминала (тот же путь остановки).
                            if self.is_ai_streaming {
                                let (label, armed) = if self.ai_stop_pending {
                                    ("⏹ …", false)
                                } else {
                                    ("⏹", true)
                                };
                                if ui.add_enabled(armed, egui::Button::new(label)).clicked() {
                                    stop = true;
                                }
                            } else if ui.button("❯").clicked() {
                                submit = true;
                            }
                        });
                    });
            });

        if stop {
            self.request_ai_stop();
        }
        if submit {
            let raw = self.ai_panel_input.trim().to_string();
            self.ai_panel_input.clear();
            if raw.is_empty() {
                return;
            }
            // Слеш-команды (/help, /run) уходят как есть: контекстная строка
            // перед ними сломала бы распознавание в шелле (starts_with('/')).
            let full = if self.ai_panel_ctx && !raw.starts_with('/') {
                let ctx_line = self.ai_context_line();
                if ctx_line.is_empty() {
                    raw.clone()
                } else {
                    format!("{}\n\n{}", ctx_line, raw)
                }
            } else {
                raw.clone()
            };
            // В историю ↑/↓ — только то, что ввёл человек: служебная строка
            // контекста в истории не нужна, в запросе она есть.
            self.push_history(&raw);
            // Новый пользовательский запрос = свежий бюджет авто-почина
            // (то же, что в send_ai_query; сбрасываем здесь, а не в общем пути).
            self.repair_attempts = 0;
            self.repair_pending = None;
            self.send_ai_query_text(full);
            // Отправили, но остаёмся в панели: спрашивают обычно цепочками.
            self.ai_panel_focus_pending = true;
        }
    }

    /// Открывает панель ИИ и ставит фокус в её строку. `prefill` — готовый
    /// вопрос: так панель получает его от кнопки «Спросить ИИ» в проводнике.
    fn open_ai_panel(&mut self, prefill: String) {
        self.ai_panel_open = true;
        self.ai_panel_focus_pending = true;
        if !prefill.is_empty() {
            self.ai_panel_input = prefill;
        }
    }

    /// Короткая подпись контекста для панели: путь проводника либо блокнот.
    fn ai_context_label(&self) -> String {
        let path = self.fs.current_path();
        if !path.is_empty() {
            format!("Файлы: {}", path)
        } else if !self.notes_text.is_empty() {
            format!("Заметки: {} симв.", self.notes_text.len())
        } else {
            String::new()
        }
    }

    /// Что прикрепить к запросу. Пишем как сказал бы человек — модель получает
    /// это внутри своего сообщения, без правок протокола и без отдельного поля.
    fn ai_context_line(&self) -> String {
        let path = self.fs.current_path();
        if !path.is_empty() {
            format!(
                "Я работаю в проводнике, открыт путь: {}. Мой вопрос про него.",
                path
            )
        } else if !self.notes_text.is_empty() {
            // Заметку целиком не тащим: длинный текст на каждом ходу съедает
            // префилл истории (24 сообщения капа) и замедляет ответ.
            let head: String = self.notes_text.chars().take(1200).collect();
            let more = if self.notes_text.chars().count() > 1200 { "…" } else { "" };
            format!(
                "Открыт блокнот ({} симв.), начало:\n{}{}",
                self.notes_text.len(),
                head,
                more
            )
        } else {
            String::new()
        }
    }

    /// 📊 Окно «Монитор системы»: график CPU, память, диск и статус бэкенда.
    /// Виджеты жили прямо на столе — с оконным хромом они стали приложением
    /// «Монитор», как диспетчер задач в Windows.
    fn draw_monitor_window(&mut self, ctx: &egui::Context) {
        self.windows.monitor.show(ctx, |ui| {
            // Сэмпл телеметрии — раз за кадр окна (как раньше раз за кадр стола).
            let mut ram_text = String::new();
            let mut disk_text = String::new();
            let mut ram_percent = 0.0f32;
            if let Ok(metrics) = self.metrics_link.lock() {
                self.cpu_history.pop_front();
                self.cpu_history.push_back(metrics.current_cpu_load);
                ram_percent = metrics.current_ram_percent;
                ram_text = metrics.ram_info_text.clone();
                disk_text = metrics.disk_info_text.clone();
            }
            let w = ui.available_width();

            // — График CPU: код перенесён из бывшего draw_chrome стола,
            //   координаты теперь относительные (окно может менять размер) —
            ui.label(egui::RichText::new("CPU LOAD").monospace().size(11.0));
            // allocate_space возвращает (Id, Response) — прямоугольник берём у Response.
            let rect = ui.allocate_space(egui::vec2(w, 110.0)).1;
            let painter = ui.painter();
            painter.rect_filled(rect, 4.0, egui::Color32::from_rgb(24, 24, 28));
            painter.rect_stroke(rect, 4.0, egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(50, 50, 56)));
            if self.cpu_history.len() > 1 {
                let plot_bottom = rect.max.y - 16.0;
                let scale = (rect.height() - 30.0).max(20.0) / 100.0;
                let steps = self.cpu_history.len().saturating_sub(1).max(1) as f32;
                let step_x = (w - 24.0) / steps;
                let line = egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(255, 60, 60));
                for i in 0..self.cpu_history.len() - 1 {
                    let x1 = rect.min.x + 12.0 + (i as f32 * step_x);
                    let y1 = plot_bottom - (self.cpu_history[i] * scale);
                    let x2 = rect.min.x + 12.0 + ((i + 1) as f32 * step_x);
                    let y2 = plot_bottom - (self.cpu_history[i + 1] * scale);
                    painter.line_segment([egui::pos2(x1, y1), egui::pos2(x2, y2)], line);
                }
            }
            painter.text(
                egui::pos2(rect.min.x + 12.0, rect.max.y - 8.0),
                egui::Align2::LEFT_CENTER,
                format!("CURRENT_LOAD: {:.1}%", self.cpu_history.back().copied().unwrap_or(0.0)),
                egui::FontId::monospace(9.0),
                egui::Color32::from_rgb(130, 130, 135),
            );
            ui.add_space(8.0);

            // — Память: строка + полоса —
            ui.label(egui::RichText::new(ram_text).monospace().size(11.0));
            ui.add(
                egui::ProgressBar::new(ram_percent / 100.0)
                    .desired_width(w)
                    .fill(egui::Color32::from_rgb(255, 60, 60)),
            );
            ui.add_space(8.0);

            // — Диск —
            ui.label(egui::RichText::new(disk_text).monospace().size(11.0));
            ui.add_space(10.0);

            // — Статус бэкенда ИИ —
            let online = self.backend_alive.load(Ordering::Relaxed);
            let (txt, col) = if online {
                (
                    format!("AI CORE: ONLINE — {} @ {}", self.ai_model_name, self.ai_endpoint),
                    egui::Color32::from_rgb(80, 220, 120),
                )
            } else {
                (
                    format!("AI CORE: OFFLINE — {}", self.ai_endpoint),
                    egui::Color32::from_rgb(255, 80, 80),
                )
            };
            ui.colored_label(col, egui::RichText::new(txt).monospace().size(10.0));
        });
    }

    /// Запомнить команду перед отправкой. Пустые строки не храним, повтор
    /// последней команды не дублируем.
    fn push_history(&mut self, cmd: &str) {
        let cmd = cmd.trim();
        if cmd.is_empty() { return; }
        if self.cmd_history.last().map(String::as_str) != Some(cmd) {
            self.cmd_history.push(cmd.to_string());
            if self.cmd_history.len() > 50 { self.cmd_history.remove(0); }
        }
        self.cmd_hist_pos = None;
    }

    /// 📝 Окно Блокнота (Notes Workspace)
    fn draw_notes_window(&mut self, ctx: &egui::Context) {
        self.windows.notes.show(ctx, |ui| {
            ui.heading("📝 VANGUARD USER NOTES");
            ui.add_space(5.0);
            egui::ScrollArea::vertical().id_source("notes_scroll").show(ui, |ui| {
                let edit = ui.add(egui::TextEdit::multiline(&mut self.notes_text).font(egui::FontId::monospace(11.0)).text_color(egui::Color32::from_rgb(0, 255, 66)).desired_width(f32::INFINITY));
                // Диск тронем в update(), один раз за кадр, а не на каждый символ.
                if edit.changed() { self.notes_dirty = true; }
            });
        });
    }

    /// 🟢 Окно Матрицы (Digital Rain Stream). Капли падают сами, без ввода
    /// пользователя, поэтому окно просит repaint собственноручно.
    fn draw_matrix_window(&mut self, ctx: &egui::Context) {
        self.windows.matrix.show(ctx, |ui| {
            ctx.request_repaint();
            let painter = ui.painter();
            let mut rng = rand::thread_rng();
            for i in 0..self.matrix_drops.len() {
                let symbol_idx = rng.gen_range(0..self.matrix_symbols.len());
                let symbol = self.matrix_symbols[symbol_idx];
                let x = (i as f32) * 20.0 + 15.0;
                let y = (self.matrix_drops[i] as f32) * 20.0 + 35.0;
                painter.text(egui::pos2(x, y), egui::Align2::CENTER_CENTER, symbol, egui::FontId::monospace(13.0), egui::Color32::from_rgb(0, 255, 66));
                if rng.gen_bool(0.12) { self.matrix_drops[i] += 1; }
                if y > 380.0 || rng.gen_bool(0.02) { self.matrix_drops[i] = 0; }
            }
        });
    }

    /// 🧹 Окно Очистителя: три стадии по таймеру; по завершении действительно
    /// выполняет /wipe (удаляет все сгенерированные скрипты).
    fn draw_cleaner_window(&mut self, ctx: &egui::Context) {
        self.windows.cleaner.show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(5.0);
                ui.heading(">> PROTOCOL CLEANUP WORKSPACE");
                ui.add_space(10.0);

                if let Some(start) = self.cleaner_timer {
                    ctx.request_repaint();
                    let elapsed = start.elapsed().as_millis();
                    if elapsed < 800 { self.cleaner_state = CleanerState::ScanSwap; }
                    else if elapsed < 1600 { self.cleaner_state = CleanerState::EraseCache; }
                    else if elapsed < 2400 { self.cleaner_state = CleanerState::OptimizeVram; }
                    else if self.cleaner_state != CleanerState::Completed {
                        self.cleaner_state = CleanerState::Completed;
                        let _ = self.shell.handle_command("/wipe");
                    }
                }

                let (text, color) = match self.cleaner_state {
                    CleanerState::Idle => ("Status: IDLE", egui::Color32::from_rgb(85, 85, 85)),
                    CleanerState::ScanSwap => ("[1/3] Scanning swap partition...", egui::Color32::from_rgb(255, 0, 0)),
                    CleanerState::EraseCache => ("[2/3] Purging temp log caches...", egui::Color32::from_rgb(255, 0, 0)),
                    CleanerState::OptimizeVram => ("[3/3] Compacting VRAM layers...", egui::Color32::from_rgb(255, 0, 0)),
                    CleanerState::Completed => (">> ENVIRONMENT FULLY OPTIMIZED!", egui::Color32::from_rgb(0, 255, 66)),
                };

                ui.colored_label(color, egui::RichText::new(text).font(egui::FontId::monospace(11.0)));
                ui.add_space(15.0);

                if self.cleaner_state == CleanerState::ScanSwap || self.cleaner_state == CleanerState::EraseCache || self.cleaner_state == CleanerState::OptimizeVram {
                    ui.add(egui::Spinner::new());
                } else {
                    let is_idle = self.cleaner_state == CleanerState::Idle || self.cleaner_state == CleanerState::Completed;
                    let btn = ui.add_enabled(is_idle, egui::Button::new("EXECUTE OVERALL CLEANUP"));
                    if btn.clicked() {
                        self.cleaner_timer = Some(Instant::now());
                        self.cleaner_state = CleanerState::ScanSwap;
                    }
                }
            });
        });
    }

    /// 🧬 Окно Neural Trainer: HF-модель, статистика журнала диалогов, кнопка старта.
    /// Подробный лог обучения идёт в GUI-чат (как у /run) — в окне только статус,
    /// чтобы не дублировать поток и не спорить с маркером стриминга.
    fn draw_trainer_window(&mut self, ctx: &egui::Context) {
        // Флаги вместо прямых вызовов: замыкание показа занято borrow'ом
        // self.windows.trainer, а start_trainer берёт &mut self целиком.
        let mut want_start = false;
        let mut want_refresh = false;
        self.windows.trainer.show(ctx, |ui| {
            ui.heading(">> SELF-FINETUNE PROTOCOL (QLoRA)");
            ui.add_space(6.0);

            ui.label("HuggingFace-модель для дообучения:");
            ui.add(egui::TextEdit::singleline(&mut self.trainer_hf_model).desired_width(320.0));
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label(format!("Реплик в журнале диалогов: {}", self.trainer_count));
                if ui.button("⟳ пересчитать").clicked() {
                    want_refresh = true;
                }
            });
            ui.add_space(6.0);

            let running = self.trainer_running.load(Ordering::SeqCst);
            let btn = ui.add_enabled(!running, egui::Button::new("▶ ЗАПУСТИТЬ ДООБУЧЕНИЕ"));
            if btn.clicked() {
                want_start = true;
            }
            if running {
                ui.add(egui::Spinner::new());
            }

            ui.add_space(6.0);
            ui.colored_label(
                egui::Color32::from_rgb(120, 220, 120),
                egui::RichText::new(self.trainer_status.as_str()).monospace().small(),
            );
            ui.add_space(6.0);
            ui.small("Дообучение идёт на Ваших собственных диалогах из терминала.\nБаза не изменяется: адаптеры копятся в trainer/runs/.");
        });
        if want_refresh {
            self.trainer_count = vanguard_os_lib::core::shell::count_dialogue_lines();
        }
        if want_start {
            self.start_trainer();
        }
    }

    /// 🧬 Запуск самообучения: python trainer/vanguard_train.py в фоновом потоке.
    /// Построчный лог уходит в GUI-чат через log_tx (та же механика, что у /run),
    /// счётчик bg_tasks держит панель задач и принудительную перерисовку живыми,
    /// а trainer_running не пускает второй параллельный запуск.
    fn start_trainer(&mut self) {
        if self.trainer_running.load(Ordering::SeqCst) {
            self.trainer_status = String::from("Тренировка уже идёт — дождитесь конца.");
            return;
        }
        if self.is_ai_streaming {
            // Обучение выгрузит модель из Ollama ради VRAM — текущий ответ ИИ
            // должно пройти до начала, иначе он упадёт посередине.
            self.trainer_status = String::from("Дождитесь готовности текущего ответа ИИ.");
            return;
        }
        self.trainer_running.store(true, Ordering::SeqCst);
        self.shell.bg_tasks.fetch_add(1, Ordering::SeqCst);
        self.trainer_status = format!("Запуск {}… лог — в чате.", self.trainer_hf_model);

        let hf = self.trainer_hf_model.clone();
        let running = Arc::clone(&self.trainer_running);
        let bg = Arc::clone(&self.shell.bg_tasks);
        let tx = self.ai_event_tx.clone();
        std::thread::spawn(move || {
            let send = |text: String| {
                let _ = tx.send(AiEvent::Token(text));
            };
            send(String::from(">> TRAINER: запуск python trainer/vanguard_train.py\n"));
            let child = std::process::Command::new("python")
                .args(["trainer/vanguard_train.py", "--hf-model", &hf])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn();
            match child {
                Ok(mut child) => {
                    // stdout построчно прямо во время обучения; stderr добираем
                    // по завершении — он короткий (ошибки загрузки модели и т.п.).
                    if let Some(out) = child.stdout.take() {
                        use std::io::{BufRead, BufReader};
                        for line in BufReader::new(out).lines().map_while(Result::ok) {
                            send(format!("T: {}\n", line));
                        }
                    }
                    let err = child
                        .wait_with_output()
                        .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                        .unwrap_or_default();
                    if !err.is_empty() {
                        send(format!("T: [stderr] {}\n", err));
                    }
                }
                Err(e) => send(format!("T: не удалось запустить python: {}\n", e)),
            }
            running.store(false, Ordering::SeqCst);
            bg.fetch_sub(1, Ordering::SeqCst);
        });
    }

    /// ⚙️ Окно «Настройки»: бэкенд ИИ (модель, reasoning_effort, keep_alive) и
    /// автозапуск демона Ollama.
    ///
    /// Любая правка сразу кладётся в окружение и в `vanguard_settings.json` —
    /// отдельной кнопки «Сохранить» нет, как и у блокнота. Всё, что трогается
    /// внутри замыкания, — только поля `self`: `show()` держит `self.windows.settings`,
    /// поэтому вызывать отсюда методы `&mut self` нельзя (паттерн окна Тренера).
    fn draw_settings_window(&mut self, ctx: &egui::Context) {
        let mut changed = false;
        let mut want_spawn = false;

        self.windows.settings.show(ctx, |ui| {
            ui.heading(">> BACKEND & DAEMON SETTINGS");
            ui.add_space(6.0);

            // Статус-строка: зелёная точка + тот же endpoint, что у пробника бэкенда.
            let online = self.backend_alive.load(Ordering::Relaxed);
            ui.horizontal(|ui| {
                let dot = if online {
                    egui::Color32::from_rgb(80, 220, 120)
                } else {
                    egui::Color32::from_rgb(255, 80, 80)
                };
                ui.colored_label(dot, if online { "● ONLINE" } else { "● OFFLINE" });
                ui.label(egui::RichText::new(self.ai_endpoint.as_str()).monospace().small());
            });
            ui.add_space(8.0);

            ui.label("Модель Ollama (тег):");
            if ui
                .add(egui::TextEdit::singleline(&mut self.settings.model).desired_width(300.0))
                .changed()
            {
                changed = true;
            }
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label("reasoning_effort:");
                egui::ComboBox::from_id_source("settings_effort")
                    .selected_text(self.settings.reasoning_effort.clone())
                    .show_ui(ui, |ui| {
                        for v in ["none", "low", "medium", "high"] {
                            if ui
                                .selectable_value(
                                    &mut self.settings.reasoning_effort,
                                    v.to_string(),
                                    v,
                                )
                                .changed()
                            {
                                changed = true;
                            }
                        }
                    });
            });
            ui.small(
                "none — мышление выключено (~1 с). low/medium/high на гибридных моделях\n\
                 добавляют 10–40 с, а на моделях без thinking Ollama ответит HTTP 400.",
            );
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label("keep_alive:");
                if ui
                    .add(egui::TextEdit::singleline(&mut self.settings.keep_alive).desired_width(120.0))
                    .changed()
                {
                    changed = true;
                }
                ui.small("-1 = модель не покидает VRAM никогда");
            });
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            // ── Демон ──
            if online {
                ui.colored_label(egui::Color32::from_rgb(80, 220, 120), "Ollama уже запущен.");
            } else if ui.button("▶ ЗАПУСТИТЬ OLLAMA СЕЙЧАС").clicked() {
                want_spawn = true;
            }
            if ui
                .checkbox(
                    &mut self.settings.ollama_autostart,
                    "Поднимать Ollama при старте Vanguard OS",
                )
                .changed()
            {
                changed = true;
            }
            ui.add_space(6.0);

            if !self.settings_status.is_empty() {
                ui.colored_label(
                    egui::Color32::from_rgb(255, 200, 80),
                    egui::RichText::new(self.settings_status.as_str()).monospace().small(),
                );
            }
            ui.add_space(4.0);
            ui.small(
                "URL и ключ — переменные VANGUARD_AI_URL / VANGUARD_AI_KEY.\n\
                 Править их из окна нельзя: пробник бэкенда резолвит host:port один раз.",
            );
        });

        // Всё, что вышло за рамки замыкания, — здесь: на &mut self целиком.
        if changed {
            self.settings.apply_to_env();
            // Статус-строка стола показывает модель — держим её в актуальном виде.
            self.ai_model_name = self.settings.model.clone();
            self.settings_status = match self.settings.save() {
                Ok(()) => format!("Сохранено в {}", settings::SETTINGS_FILE),
                Err(e) => format!("Не удалось сохранить: {}", e),
            };
        }
        if want_spawn {
            self.settings_status = match settings::spawn_ollama() {
                Ok(()) => String::from("Ollama запускается… статус обновится через ~2 с."),
                Err(e) => format!("Не удалось запустить Ollama: {}", e),
            };
        }
    }

    /// 🖥️ Диспетчер устройств: реальная аппаратура через `Get-PnPDevice` в ядре
    /// (только чтение). Опрос — только кнопкой «Обновить»: PowerShell стоит
    /// ~1 с, каждый кадр его дёргать нельзя. Само рисование без IPC.
    fn draw_devices_window(&mut self, ctx: &egui::Context) {
        // Запросы к ядру откладываются и исполняются после show(): замыкание
        // не может взять &mut self целиком — окно уже держит borrow поля.
        let mut want_call: Option<Request> = None;
        self.windows.devices.show(ctx, |ui| {
            let dim = egui::Color32::from_rgb(85, 85, 85);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(self.devices_pending.is_none(), egui::Button::new("⟳ Обновить"))
                    .clicked()
                {
                    want_call = Some(Request::HwDevices);
                }
                ui.colored_label(dim, self.devices_status.as_str());
            });
            ui.separator();

            if self.devices.is_empty() {
                ui.colored_label(
                    egui::Color32::from_rgb(85, 85, 85),
                    if self.devices_pending.is_some() {
                        "Опрос драйверов в ядре…"
                    } else {
                        "Пусто — нажмите «Обновить»"
                    },
                );
                return;
            }

            egui::ScrollArea::vertical()
                .id_source("devices_list")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Список отсортирован в devices_drain: класс, потом имя.
                    let mut last_class = String::new();
                    for d in &self.devices {
                        if d.class != last_class {
                            last_class = d.class.clone();
                            ui.add_space(6.0);
                            let title = if last_class.is_empty() {
                                "(без класса)"
                            } else {
                                last_class.as_str()
                            };
                            ui.label(egui::RichText::new(title).strong().size(12.0));
                        }
                        ui.horizontal(|ui| {
                            // Три цвета: OK зелёный, Unknown серый (PnP так
                            // честно отдаёт исправные HID — это не ошибка),
                            // всё остальное красное.
                            let up = d.status.to_ascii_uppercase();
                            let color = if up == "OK" {
                                egui::Color32::from_rgb(0, 255, 66)
                            } else if up.is_empty() || up == "UNKNOWN" {
                                egui::Color32::from_rgb(150, 150, 160)
                            } else {
                                egui::Color32::from_rgb(255, 110, 110)
                            };
                            ui.colored_label(color, &d.status);
                            // У части устройств FriendlyName пуст — показываем id.
                            if d.name.is_empty() {
                                ui.colored_label(
                                    egui::Color32::from_rgb(150, 150, 160),
                                    &d.instance,
                                );
                            } else {
                                ui.label(&d.name);
                            }
                        });
                    }
                });

            // ── Виртуальные драйверы: модули из drivers/ с тумблером ──
            ui.separator();
            ui.label(
                egui::RichText::new(format!(
                    "Виртуальные драйверы ({})",
                    self.device_drivers.len()
                ))
                .size(13.0)
                .strong(),
            );
            if self.device_drivers.is_empty() {
                ui.colored_label(dim, "модулей нет — положите drivers/<id>/driver.json");
            }
            for d in &self.device_drivers {
                ui.horizontal(|ui| {
                    if ui
                        .small_button(if d.enabled { "Вкл" } else { "Выкл" })
                        .clicked()
                    {
                        want_call = Some(Request::SetDriver {
                            id: d.id.clone(),
                            enabled: !d.enabled,
                        });
                    }
                    ui.label(&d.name);
                    ui.colored_label(dim, &d.class);
                    if !d.desc.is_empty() {
                        ui.colored_label(egui::Color32::from_rgb(120, 120, 130), &d.desc);
                    }
                });
            }
        });
        if let Some(req) = want_call {
            self.devices_call(req);
        }
    }

    /// Запрос к ядру для диспетчера (опрос `HwDevices` или тумблер `SetDriver`).
    /// Принцип fs_spawn: канал на задачу, bg_tasks берётся здесь и снимается
    /// **в devices_drain** — иначе egui уснёт с непрочитанным ответом в канале.
    fn devices_call(&mut self, req: Request) {
        if self.devices_pending.is_some() {
            self.devices_status = String::from("Предыдущий запрос к ядру ещё идёт…");
            return;
        }
        let (tx, rx) = mpsc::channel::<Result<DeviceView, String>>();
        self.devices_pending = Some(rx);
        self.devices_status = match &req {
            Request::SetDriver { .. } => String::from("Переключение драйвера…"),
            _ => String::from("Опрос драйверов в ядре…"),
        };
        self.shell.bg_tasks.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            let payload: Result<DeviceView, String> = (|| {
                let json = serde_json::to_string(&req)
                    .map_err(|e| format!("сериализация: {}", e))?;
                let reply = crate::ipc_client::call(&json);
                if !reply.ok {
                    return Err(reply.text.trim().to_string());
                }
                serde_json::from_str(&reply.text).map_err(|e| format!("ядро ответило не тем: {}", e))
            })();
            let _ = tx.send(payload);
            // fetch_sub намеренно не здесь — дренирует update(), как у fs_spawn.
        });
    }

    /// Чтение ответа опроса: снимает задачу, подводит bg_tasks к нулю и
    /// сортирует список под дерево окна (класс, потом имя).
    fn devices_drain(&mut self) {
        let Some(rx) = &self.devices_pending else { return; };
        let payload = match rx.try_recv() {
            Ok(p) => p,
            Err(mpsc::TryRecvError::Empty) => return,
            // Поток умер, не отправив ответа: иначе busy и bg_tasks залипнут
            // навсегда, и repaint-гард будет крутить кадры впустую.
            Err(mpsc::TryRecvError::Disconnected) => Err(String::from("поток опроса оборвался")),
        };
        self.devices_pending = None;
        self.shell.bg_tasks.fetch_sub(1, Ordering::SeqCst);
        self.devices_status = match &payload {
            Ok(view) => {
                let virt = view.devices.iter().filter(|d| d.virtual_dev).count();
                format!("Устройств: {} (виртуальных: {})", view.devices.len(), virt)
            }
            Err(e) => format!("Ошибка: {}", e),
        };
        if let Ok(mut view) = payload {
            view.devices
                .sort_by_key(|a| (a.class.to_lowercase(), a.name.to_lowercase()));
            self.devices = view.devices;
            self.device_drivers = view.drivers;
        }
    }

    /// 🌐 Окно «Сеть»: адаптеры с адресами и Wi-Fi-эфир. Только чтение —
    /// переключать нечего, опрос идёт при первом открытии (статус пуст только
    /// до первого ответа: и успех, и ошибка его заполняют — автоцикла нет)
    /// и по кнопке «Обновить». Запрос откладывается до show(), как у devices:
    /// замыкание держит borrow поля, а net_call — метод всего `self`.
    fn draw_networks_window(&mut self, ctx: &egui::Context) {
        let mut want_call = false;
        let mut want_act: Option<(String, bool)> = None;
        let mut want_diag: Option<(&'static str, String)> = None;
        self.windows.networks.show(ctx, |ui| {
            let dim = egui::Color32::from_rgb(85, 85, 85);
            if self.net_status.is_empty() && self.net_pending.is_none() {
                want_call = true;
            }
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(self.net_pending.is_none(), egui::Button::new("⟳ Обновить"))
                    .clicked()
                {
                    want_call = true;
                }
                ui.colored_label(dim, self.net_status.as_str());
            });
            ui.separator();

            // 📈 Живые скорости из телеметрии (sysinfo в daemon'е оболочки —
            // без IPC и без PowerShell на каждый тик). Снапшот берём по номеру
            // тика daemon'а: одна точка графика за тик (500 мс), а не за кадр.
            let mut rx_now = 0u64;
            let mut tx_now = 0u64;
            if let Ok(metrics) = self.metrics_link.lock() {
                rx_now = metrics.net_rates.iter().map(|r| r.rx_bps).sum();
                tx_now = metrics.net_rates.iter().map(|r| r.tx_bps).sum();
                if metrics.tick != self.net_hist_tick {
                    self.net_hist_tick = metrics.tick;
                    self.net_rates = metrics.net_rates.clone();
                    self.net_hist.push_back((rx_now as f64, tx_now as f64));
                    // Хвост ~90 с при тике 500 мс: хватает увидеть всплеск,
                    // не раздувая память на бесконечном приёме.
                    while self.net_hist.len() > 180 {
                        self.net_hist.pop_front();
                    }
                }
            }

            // — График RX/TX: тот же painter-стиль, что CPU в Мониторе (egui
            //   0.28 без egui::plot). Две линии на одной панели; шкала — по
            //   пику хвоста с полом в 64 КБ/с, иначе «тишина» дёргала бы
            //   линию от каждого фонового пакета.
            ui.label(egui::RichText::new("TRAFFIC RX/TX").monospace().size(11.0));
            let w = ui.available_width();
            let rect = ui.allocate_space(egui::vec2(w, 110.0)).1;
            let painter = ui.painter();
            painter.rect_filled(rect, 4.0, egui::Color32::from_rgb(24, 24, 28));
            painter.rect_stroke(rect, 4.0, egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(50, 50, 56)));
            let peak = self
                .net_hist
                .iter()
                .fold(0.0f64, |m, (rx, tx)| m.max(*rx).max(*tx))
                .max(64.0 * 1024.0);
            if self.net_hist.len() > 1 {
                let scale = ((rect.height() - 30.0).max(20.0)) / peak as f32;
                let plot_bottom = rect.max.y - 16.0;
                let steps = (self.net_hist.len() - 1).max(1) as f32;
                let step_x = (w - 24.0) / steps;
                // Индекс 0 = RX (зелёная, как «скачивание»), 1 = TX (синяя).
                for (idx, col) in [
                    (0usize, egui::Color32::from_rgb(80, 220, 120)),
                    (1usize, egui::Color32::from_rgb(90, 160, 255)),
                ] {
                    let line = egui::Stroke::new(2.0_f32, col);
                    for i in 0..self.net_hist.len() - 1 {
                        let v1 = if idx == 0 { self.net_hist[i].0 } else { self.net_hist[i].1 };
                        let v2 = if idx == 0 { self.net_hist[i + 1].0 } else { self.net_hist[i + 1].1 };
                        let x1 = rect.min.x + 12.0 + (i as f32 * step_x);
                        let y1 = plot_bottom - (v1 as f32 * scale);
                        let x2 = rect.min.x + 12.0 + ((i + 1) as f32 * step_x);
                        let y2 = plot_bottom - (v2 as f32 * scale);
                        painter.line_segment([egui::pos2(x1, y1), egui::pos2(x2, y2)], line);
                    }
                }
            }
            painter.text(
                egui::pos2(rect.min.x + 12.0, rect.max.y - 8.0),
                egui::Align2::LEFT_CENTER,
                format!("RX {}   TX {}   PEAK {}", fmt_bps(rx_now), fmt_bps(tx_now), fmt_bps(peak as u64)),
                egui::FontId::monospace(9.0),
                egui::Color32::from_rgb(130, 130, 135),
            );
            ui.separator();

            if self.nets.is_empty() {
                ui.colored_label(
                    dim,
                    if self.net_pending.is_some() {
                        "Опрос сети в ядре…"
                    } else {
                        "Нет данных — нажмите «Обновить»"
                    },
                );
                return;
            }

            egui::ScrollArea::vertical()
                .id_source("networks_list")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for a in &self.nets {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            // Три цвета: Up зелёный; Disconnected/Disabled —
                            // серый (честное «разомкнуто», не ошибка, та же
                            // логика, что у статусов PnP); прочее красное.
                            let st = a.status.to_ascii_uppercase();
                            let color = if st == "UP" {
                                egui::Color32::from_rgb(0, 255, 66)
                            } else if st.is_empty()
                                || st.contains("DISCONNECT")
                                || st.contains("DISABLE")
                            {
                                egui::Color32::from_rgb(150, 150, 160)
                            } else {
                                egui::Color32::from_rgb(255, 110, 110)
                            };
                            ui.colored_label(color, &a.status);
                            ui.label(egui::RichText::new(&a.name).strong().size(12.0));
                            ui.colored_label(dim, &a.speed);
                            // ↓/↑ из телеметрии: имя sysinfo матчится с именем
                            // Get-NetAdapter регистронезависимо; не совпало —
                            // просто не показываем (пустая строка честнее лжи).
                            // Цвета те же, что линий на графике.
                            if let Some(r) = self.net_rates.iter().find(|r| r.name.eq_ignore_ascii_case(&a.name)) {
                                ui.colored_label(egui::Color32::from_rgb(80, 220, 120), format!("↓{}", fmt_bps(r.rx_bps)));
                                ui.colored_label(egui::Color32::from_rgb(90, 160, 255), format!("↑{}", fmt_bps(r.tx_bps)));
                            }
                        });
                        if !a.desc.is_empty() {
                            ui.colored_label(egui::Color32::from_rgb(120, 120, 130), &a.desc);
                        }
                        // Адреса одной строкой; пустые поля просто не показываем.
                        // Справа — вкл/выкл адаптера: уходит в ядро → runas-мост,
                        // UAC подтверждает пользователь (авто-подтверждения нет).
                        let mut row = Vec::new();
                        if !a.ipv4.is_empty() {
                            row.push(format!("IPv4: {}", a.ipv4));
                        }
                        if !a.gw.is_empty() {
                            row.push(format!("шлюз: {}", a.gw));
                        }
                        if !a.dns.is_empty() {
                            row.push(format!("DNS: {}", a.dns));
                        }
                        ui.horizontal(|ui| {
                            if !row.is_empty() {
                                ui.colored_label(
                                    egui::Color32::from_rgb(160, 160, 170),
                                    row.join("   ·   "),
                                );
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                // «Up» у Get-NetAdapter — заглавными в любом регистре вывода.
                                let up = a.status.eq_ignore_ascii_case("Up");
                                let label = if up { "⊘ Откл." } else { "● Вкл." };
                                let resp = ui.add_enabled(self.net_act_pending.is_none(), egui::Button::new(label));
                                if resp.clicked() {
                                    want_act = Some((a.name.clone(), !up));
                                }
                                resp.on_hover_text(if up {
                                    "Отключить адаптер — PowerShell запросит повышенные права (UAC)"
                                } else {
                                    "Включить адаптер — PowerShell запросит повышенные права (UAC)"
                                });
                            });
                        });
                    }
                });

            // ── Диагностика: реальные инструменты Windows, без повышенных
            //    прав. Шлюз — по эвристике «Up + есть шлюз + есть DNS» (на
            //    обычной машине это и есть маршрут по умолчанию; честнее был
            //    бы Find-NetRoute, но он добавил бы вызов PowerShell в каждый
            //    опрос), запасной вариант — просто «Up + шлюз».
            ui.separator();
            ui.horizontal(|ui| {
                let busy = self.net_diag_pending.is_some();
                let gw = self
                    .nets
                    .iter()
                    .find(|a| !a.gw.is_empty() && a.status.eq_ignore_ascii_case("Up") && !a.dns.is_empty())
                    .or_else(|| self.nets.iter().find(|a| !a.gw.is_empty() && a.status.eq_ignore_ascii_case("Up")))
                    // В поле gw может быть несколько адресов через запятую —
                    // инструменту нужен один, берём первый.
                    .map(|a| a.gw.split(',').next().unwrap_or("").trim().to_string())
                    .filter(|g| !g.is_empty());
                if ui.add_enabled(busy || gw.is_some(), egui::Button::new("Ping шлюза")).clicked() {
                    if let Some(g) = &gw {
                        want_diag = Some(("ping", g.clone()));
                    }
                }
                if ui.add_enabled(busy, egui::Button::new("Ping 1.1.1.1")).clicked() {
                    want_diag = Some(("ping", String::from("1.1.1.1")));
                }
                if ui.add_enabled(busy || gw.is_some(), egui::Button::new("Tracert шлюза")).clicked() {
                    if let Some(g) = &gw {
                        want_diag = Some(("tracert", g.clone()));
                    }
                }
                if ui.add_enabled(busy, egui::Button::new("DNS")).clicked() {
                    want_diag = Some(("nslookup", String::from("github.com")));
                }
            });
            if !self.net_diag_text.is_empty() {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&self.net_diag_text)
                            .monospace()
                            .size(10.0)
                            .color(egui::Color32::from_rgb(160, 160, 170)),
                    )
                    .wrap(),
                );
            }

            // ── Wi-Fi-эфир ──
            ui.separator();
            ui.label(
                egui::RichText::new(format!("Wi-Fi ({})", self.wifi.len()))
                    .size(13.0)
                    .strong(),
            );
            if !self.wifi_hw {
                ui.colored_label(dim, "Wi-Fi-аппаратура не найдена");
            } else if self.wifi.is_empty() {
                ui.colored_label(dim, "сетей не видно — адаптер выключен или эфир пуст");
            }
            for w in &self.wifi {
                ui.horizontal(|ui| {
                    // Скрытая сеть приходит с пустым SSID — называем честно.
                    if w.ssid.is_empty() {
                        ui.colored_label(dim, "(скрытая сеть)");
                    } else {
                        ui.label(&w.ssid);
                    }
                    // Цвет сигнала, как у полосок strength в Windows.
                    let c = if w.signal >= 70 {
                        egui::Color32::from_rgb(0, 255, 66)
                    } else if w.signal >= 40 {
                        egui::Color32::from_rgb(255, 200, 0)
                    } else {
                        egui::Color32::from_rgb(255, 110, 110)
                    };
                    ui.colored_label(c, format!("{}%", w.signal));
                });
            }
        });
        if want_call {
            self.net_call();
        }
        // Действие отложено до show(): замыкание держит borrow полей, net_act —
        // метод всего self (тот же приём, что want_call).
        if let Some((name, enable)) = want_act {
            self.net_act(name, enable);
        }
        if let Some((kind, target)) = want_diag {
            self.net_diag(kind, target);
        }
    }

    /// Запрос к ядру для окна «Сеть» — всегда [`Request::NetStatus`], других
    /// там нет. Принцип devices_call: канал на задачу, bg_tasks берётся здесь
    /// и снимается **в net_drain** — иначе egui уснёт с непрочитанным ответом,
    /// а repaint-гард будет крутить кадры впустую.
    fn net_call(&mut self) {
        if self.net_pending.is_some() {
            self.net_status = String::from("Предыдущий запрос к ядру ещё идёт…");
            return;
        }
        let req = Request::NetStatus;
        let (tx, rx) = mpsc::channel::<Result<NetView, String>>();
        self.net_pending = Some(rx);
        self.net_status = String::from("Опрос сети в ядре…");
        self.shell.bg_tasks.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            let payload: Result<NetView, String> = (|| {
                let json = serde_json::to_string(&req)
                    .map_err(|e| format!("сериализация: {}", e))?;
                let reply = crate::ipc_client::call(&json);
                if !reply.ok {
                    return Err(reply.text.trim().to_string());
                }
                serde_json::from_str(&reply.text).map_err(|e| format!("ядро ответило не тем: {}", e))
            })();
            let _ = tx.send(payload);
            // fetch_sub намеренно не здесь — дренирует update(), как у fs_spawn.
        });
    }

    /// Вкл/выкл адаптера через ядро (SetAdapter → runas-мост). UAC-диалог
    /// подтверждает пользователь, итог виден по свежему опросу — поэтому здесь
    /// статус только «запрос ушёл», а не «адаптер переключён».
    fn net_act(&mut self, name: String, enable: bool) {
        if self.net_act_pending.is_some() {
            self.net_status = String::from("Предыдущий запрос ещё идёт…");
            return;
        }
        let req = Request::SetAdapter { name: name.clone(), enable };
        let (tx, rx) = mpsc::channel::<Result<String, String>>();
        self.net_act_pending = Some(rx);
        self.net_status = if enable {
            format!("Запрос на включение «{}»…", name)
        } else {
            format!("Запрос на отключение «{}»…", name)
        };
        self.shell.bg_tasks.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            let payload: Result<String, String> = (|| {
                let json = serde_json::to_string(&req)
                    .map_err(|e| format!("сериализация: {}", e))?;
                let reply = crate::ipc_client::call(&json);
                if !reply.ok {
                    return Err(reply.text.trim().to_string());
                }
                Ok(reply.text.trim().to_string())
            })();
            let _ = tx.send(payload);
            // fetch_sub намеренно не здесь — дренирует update(), как у fs_spawn.
        });
    }

    /// Ответы сети: три независимых канала — опрос [`Request::NetStatus`],
    /// действие [`Request::SetAdapter`] и диагностика (ping/tracert/nslookup) —
    /// все дренируются безусловно (принцип fs_drain: ответ обязан дочитаться,
    /// иначе bg_tasks залипнет, а repaint-гард будет крутить кадры впустую).
    fn net_drain(&mut self) {
        self.net_drain_status();
        self.net_drain_act();
        self.net_drain_diag();
    }

    /// Чтение ответа опроса сети: снимает задачу и подводит bg_tasks к нулю.
    fn net_drain_status(&mut self) {
        let Some(rx) = &self.net_pending else { return; };
        let payload = match rx.try_recv() {
            Ok(p) => p,
            Err(mpsc::TryRecvError::Empty) => return,
            // Поток умер, не отправив ответа: иначе pending и bg_tasks залипнут
            // навсегда, и repaint-гард будет крутить кадры впустую.
            Err(mpsc::TryRecvError::Disconnected) => Err(String::from("поток опроса оборвался")),
        };
        self.net_pending = None;
        self.shell.bg_tasks.fetch_sub(1, Ordering::SeqCst);
        self.net_status = match &payload {
            Ok(v) => format!("Адаптеров: {}, сетей Wi-Fi: {}", v.adapters.len(), v.wifi.len()),
            Err(e) => format!("Ошибка: {}", e),
        };
        if let Ok(v) = payload {
            self.nets = v.adapters;
            self.wifi = v.wifi;
            self.wifi_hw = v.wifi_hw;
        }
    }

    /// Ответ на вкл/выкл адаптера: мост отвечает после отправки UAC-запроса,
    /// фактическое состояние придёт только со следующим «Обновить».
    fn net_drain_act(&mut self) {
        let Some(rx) = &self.net_act_pending else { return; };
        let payload = match rx.try_recv() {
            Ok(p) => p,
            Err(mpsc::TryRecvError::Empty) => return,
            // Поток умер, не отправив ответа: иначе pending и bg_tasks залипнут.
            Err(mpsc::TryRecvError::Disconnected) => Err(String::from("поток действия оборвался")),
        };
        self.net_act_pending = None;
        self.shell.bg_tasks.fetch_sub(1, Ordering::SeqCst);
        self.net_status = match payload {
            Ok(t) => t,
            Err(e) => format!("Ошибка: {}", e),
        };
    }

    /// Диагностика сети (ping/tracert/nslookup): реальные инструменты Windows,
    /// **локально из шелла** — без IPC, прецедент `term_run_tool` в shell.rs.
    /// Инструментам не нужны права, поэтому идём через `cmd /C`, а не через ядро.
    ///
    /// Две ловушки, обе обойдены здесь:
    /// - русская Windows пишет вывод cp866 → `from_utf8_lossy` дал бы мусор в
    ///   окне; чинится обёрткой `chcp 65001 >nul & …` (cp866 же стоит в
    ///   терминале — там lossy-мусор терпим, в окне нет);
    /// - цель подставляется в командную строку → жёсткий charset-белый список
    ///   (адрес/домен/шлюз целиком из него состоит), инъекция невозможна.
    /// Флаги зашиты (`-n 4 -w 1000`, `tracert -d -w 1000 -h 8`) — это и есть
    /// ограничение аргументов; статус процесса не проверяем: таймаут ping —
    /// тоже валидный результат («100% потерь» честнее «ошибки запуска»).
    fn net_diag(&mut self, kind: &'static str, target: String) {
        if self.net_diag_pending.is_some() {
            self.net_diag_text = String::from("Предыдущая диагностика ещё идёт…");
            return;
        }
        let ok_target = !target.is_empty()
            && target.len() <= 200
            && target.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '_'));
        if !ok_target {
            self.net_diag_text = format!("Кривая цель: «{}»", target);
            return;
        }
        let line = match kind {
            "ping" => format!("ping -n 4 -w 1000 {}", target),
            "tracert" => format!("tracert -d -w 1000 -h 8 {}", target),
            _ => format!("nslookup {}", target),
        };
        self.net_diag_text = format!("{} — выполняется…", line);
        let (tx, rx) = mpsc::channel::<Result<String, String>>();
        self.net_diag_pending = Some(rx);
        self.shell.bg_tasks.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            let payload: Result<String, String> = (|| {
                // chcp 65001 — до инструмента; `>nul` прячет его собственный
                // эхо, иначе в хвосте окажется «Current code page: 65001».
                let wrapped = format!("chcp 65001 >nul & {}", line);
                let out = std::process::Command::new("cmd")
                    .args(["/C", &wrapped])
                    .output()
                    .map_err(|e| format!("не удалось запустить: {}", e))?;
                let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                if text.trim().is_empty() && !err.is_empty() {
                    text = err;
                }
                // Хвост 24 непустых строки: tracert на длинной трассе длиннее
                // окна, а первые строки — обычно просто заголовок инструмента.
                let tail: Vec<&str> = text
                    .lines()
                    .map(str::trim_end)
                    .filter(|l| !l.trim().is_empty())
                    .rev()
                    .take(24)
                    .collect();
                let mut out = String::new();
                for l in tail.iter().rev() {
                    out.push_str(l);
                    out.push('\n');
                }
                Ok(out.trim_end().to_string())
            })();
            let _ = tx.send(payload);
            // fetch_sub намеренно не здесь — дренирует update(), как у fs_spawn.
        });
    }

    /// Ответ диагностики: снимает задачу и кладёт текст в панель окна.
    fn net_drain_diag(&mut self) {
        let Some(rx) = &self.net_diag_pending else { return; };
        let payload = match rx.try_recv() {
            Ok(p) => p,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(String::from("поток диагностики оборвался")),
        };
        self.net_diag_pending = None;
        self.shell.bg_tasks.fetch_sub(1, Ordering::SeqCst);
        self.net_diag_text = match payload {
            Ok(t) => t,
            Err(e) => format!("Ошибка: {}", e),
        };
    }

    /// 🚀 Лаунчер: слева установленные приложения (`apps/`), справа магазин
    /// (`store/`), ниже — сгенерированные ИИ скрипты. Действия с приложениями
    /// исполняются прямо в замыкании: там нужны только поля `apps_*` и чистые
    /// функции `apps::*`. Запуск скрипта возвращается наружу (как в проводнике):
    /// `/run` идёт в ядро через try_core_run, которому нужно &mut self целиком.
    fn draw_apps_window(&mut self, ctx: &egui::Context) -> Option<String> {
        let mut launch_id: Option<String> = None;
        self.windows.apps.show(ctx, |ui| {
            let installed = apps::scan_apps("apps");
            let store: Vec<apps::AppInfo> = apps::scan_apps("store")
                .into_iter()
                .filter(|s| !installed.iter().any(|i| i.manifest.id == s.manifest.id))
                .collect();

            // Выбор мог пережить удаление или установку извне — сбрасываем.
            if let Some(sel) = &self.apps_sel {
                if !installed.iter().chain(store.iter()).any(|a| &a.manifest.id == sel) {
                    self.apps_sel = None;
                    self.apps_confirm = None;
                }
            }
            let sel = self.apps_sel.clone();
            let sel_in_installed = sel
                .as_deref()
                .is_some_and(|s| installed.iter().any(|a| a.manifest.id == s));
            let sel_in_store =
                sel.as_deref().is_some_and(|s| store.iter().any(|a| a.manifest.id == s));

            let dim = egui::Color32::from_rgb(85, 85, 85);
            let pane_h = 150.0;
            ui.columns(2, |cols| {
                // ── Левая панель: установленные ──
                cols[0].label(
                    egui::RichText::new(format!("Установленные ({})", installed.len()))
                        .size(13.0)
                        .strong(),
                );
                egui::ScrollArea::vertical()
                    .id_source("apps_installed")
                    .max_height(pane_h)
                    .auto_shrink([false, true])
                    .show(&mut cols[0], |ui| {
                        if installed.is_empty() {
                            ui.colored_label(dim, "пусто — установите из магазина справа");
                        }
                        for a in &installed {
                            let on = sel.as_deref() == Some(a.manifest.id.as_str());
                            let label =
                                format!("{}  {} {}", a.manifest.icon, a.manifest.name, a.manifest.version);
                            let row = ui.selectable_label(on, label);
                            let row = if a.manifest.desc.is_empty() {
                                row
                            } else {
                                row.on_hover_text(&a.manifest.desc)
                            };
                            if row.clicked() {
                                self.apps_sel = Some(a.manifest.id.clone());
                                self.apps_confirm = None;
                            }
                        }
                    });
                cols[0].horizontal(|ui| {
                    if ui
                        .add_enabled(sel_in_installed, egui::Button::new("▶ Запустить"))
                        .clicked()
                    {
                        if let Some(a) = installed
                            .iter()
                            .find(|a| Some(a.manifest.id.as_str()) == sel.as_deref())
                        {
                            self.apps_status = match launch_app_soft(
                                &mut self.ai_text_area,
                                &self.shell.bg_tasks,
                                &self.shell.log_tx,
                                a,
                            ) {
                                Ok(AppLaunch::Pid(pid)) => {
                                    format!("▶ Запущено: {} (PID {})", a.manifest.name, pid)
                                }
                                Ok(AppLaunch::Pending) => {
                                    format!("C#: сборка «{}» — статус в чате", a.manifest.name)
                                }
                                Err(e) => format!("Ошибка запуска: {}", e),
                            };
                        }
                    }
                    if ui
                        .add_enabled(sel_in_installed, egui::Button::new("📂 Папка"))
                        .clicked()
                    {
                        if let Some(a) = installed
                            .iter()
                            .find(|a| Some(a.manifest.id.as_str()) == sel.as_deref())
                        {
                            self.apps_status = match sys_open(&a.dir.to_string_lossy()) {
                                Ok(()) => format!("Открыта: {}", a.dir.display()),
                                Err(e) => format!("Ошибка: {}", e),
                            };
                        }
                    }
                });
                cols[0].horizontal(|ui| {
                    // Удаление — два клика, как ✕ Удалить в проводнике: один
                    // случайный клик не должен стереть папку.
                    let armed = sel_in_installed && self.apps_confirm.as_deref() == sel.as_deref();
                    let label = if armed { "✕ Точно удалить?" } else { "✕ Удалить" };
                    if ui.add_enabled(sel_in_installed, egui::Button::new(label)).clicked() {
                        let id = sel.clone().unwrap_or_default();
                        if armed {
                            self.apps_status = match apps::uninstall_app(&id) {
                                Ok(m) => {
                                    self.apps_sel = None;
                                    self.apps_confirm = None;
                                    m
                                }
                                Err(e) => format!("Ошибка: {}", e),
                            };
                        } else {
                            self.apps_confirm = sel.clone();
                            self.apps_status = format!("Удалить «{}»? Нажмите ещё раз.", id);
                        }
                    }
                });

                // ── Правая панель: магазин ──
                cols[1].label(
                    egui::RichText::new(format!("Магазин ({})", store.len()))
                        .size(13.0)
                        .strong(),
                );
                egui::ScrollArea::vertical()
                    .id_source("apps_store")
                    .max_height(pane_h)
                    .auto_shrink([false, true])
                    .show(&mut cols[1], |ui| {
                        if store.is_empty() {
                            ui.colored_label(dim, "пусто — положите приложение в store/<id>/");
                        }
                        for a in &store {
                            let on = sel.as_deref() == Some(a.manifest.id.as_str());
                            let row = ui.selectable_label(
                                on,
                                format!("{}  {}", a.manifest.icon, a.manifest.name),
                            );
                            let row = if a.manifest.desc.is_empty() {
                                row
                            } else {
                                row.on_hover_text(&a.manifest.desc)
                            };
                            if row.clicked() {
                                self.apps_sel = Some(a.manifest.id.clone());
                                self.apps_confirm = None;
                            }
                        }
                    });
                cols[1].horizontal(|ui| {
                    if ui
                        .add_enabled(sel_in_store, egui::Button::new("⬇ Установить"))
                        .clicked()
                    {
                        let id = sel.clone().unwrap_or_default();
                        self.apps_status = match apps::install_app(&id) {
                            Ok(m) => m,
                            Err(e) => format!("Ошибка: {}", e),
                        };
                        // Выбор не снимаем: id теперь в installed, и слева
                        // уже доступны «Запустить» и «Удалить».
                    }
                });
            });

            ui.separator();
            if self.apps_status.is_empty() {
                ui.colored_label(dim, "выберите приложение для запуска или установки");
            } else {
                let bad = self.apps_status.starts_with("Ошибка");
                ui.colored_label(
                    if bad {
                        egui::Color32::from_rgb(255, 110, 110)
                    } else {
                        egui::Color32::from_rgb(0, 255, 66)
                    },
                    self.apps_status.as_str(),
                );
            }
            ui.separator();

            // ── Наследие LAUNCHER'а: сгенерированные ИИ скрипты, запуск через /run ──
            ui.label(egui::RichText::new("Сгенерированные скрипты").size(13.0).strong());
            let mut files = Vec::new();
            if let Ok(entries) = glob("vanguard_gen_*.py") { for e in entries.flatten() { files.push(e); } }

            if files.is_empty() {
                ui.colored_label(dim, "No compiled scripts found.");
                return;
            }

            egui::ScrollArea::vertical().id_source("registry_scroll").show(ui, |ui| {
                for path in files {
                    let id = script_id_from_path(&path.to_string_lossy()).unwrap_or_else(|| "???".to_string());
                    let btn = ui.add(egui::Button::new(format!("▶ LAUNCH: vanguard_gen_{}.py", id)).fill(egui::Color32::from_rgb(16, 16, 16)).stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(0, 255, 66))));
                    if btn.clicked() { launch_id = Some(id); }
                    ui.add_space(4.0);
                }
            });
        });
        launch_id
    }

    /// 🗂 Окно проводника скриптов: список vanguard_gen_*.py слева, их код справа.
    /// Перечень читается с диска каждый кадр — файлов единицы, а кэш пришлось бы
    /// инвалидировать и после удаления из самого окна, и после /wipe.
    /// Запуск не делается прямо здесь: run_shell_command берёт &mut self целиком,
    /// а окно уже занято borrow'ом, поэтому ID возвращается наружу и исполняется
    /// вызывающим кодом после show().
    fn draw_scripts_window(&mut self, ctx: &egui::Context) -> Option<String> {
        let mut explorer_run: Option<String> = None;
        self.windows.scripts.show(ctx, |ui| {
            let mut files: Vec<String> = Vec::new();
            if let Ok(entries) = glob("vanguard_gen_*.py") {
                for e in entries.flatten() { files.push(e.to_string_lossy().into_owned()); }
            }

            // Выбранного файла могло не стать — удалили из этого окна или через /wipe.
            if let Some(sel) = &self.explorer_sel {
                if !files.iter().any(|f| f == sel) {
                    self.explorer_sel = None;
                    self.explorer_code.clear();
                    self.explorer_status = String::from("Файл исчез — выбор сброшен.");
                }
            }

            ui.horizontal(|ui| {
                let has_sel = self.explorer_sel.is_some();
                if ui.add_enabled(has_sel, egui::Button::new("▶ RUN")).clicked() {
                    if let Some(path) = self.explorer_sel.clone() {
                        match script_id_from_path(&path) {
                            Some(id) => {
                                explorer_run = Some(id);
                                self.explorer_status = format!("Запущен в фоне: {}", path);
                            }
                            None => self.explorer_status = String::from("Не удалось разобрать ID из имени файла."),
                        }
                    }
                }
                if ui.add_enabled(has_sel, egui::Button::new("✕ DELETE")).clicked() {
                    if let Some(path) = self.explorer_sel.clone() {
                        match std::fs::remove_file(&path) {
                            Ok(_) => {
                                self.explorer_sel = None;
                                self.explorer_code.clear();
                                self.explorer_status = format!("Удалён: {}", path);
                            }
                            Err(e) => self.explorer_status = format!("Ошибка удаления {}: {}", path, e),
                        }
                    }
                }
                ui.separator();
                ui.colored_label(egui::Color32::from_rgb(85, 85, 85), format!("{} scripts", files.len()));
            });
            ui.colored_label(egui::Color32::from_rgb(0, 255, 66), self.explorer_status.as_str());
            ui.separator();

            if files.is_empty() {
                ui.colored_label(egui::Color32::from_rgb(85, 85, 85),
                    "REGISTRY EMPTY — попросите ИИ написать скрипт, потом /apps.");
                return;
            }

            ui.horizontal(|ui| {
                // Слева — перечень файлов
                egui::ScrollArea::vertical().id_source("explorer_list").max_width(190.0).show(ui, |ui| {
                    // top_down вместо унаследованного left_to_right: имена должны
                    // идти столбиком, а не одной строкой (подробнее — в draw_fs_window).
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        for f in &files {
                            let short = std::path::Path::new(f)
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| f.clone());
                            let selected = self.explorer_sel.as_deref() == Some(f.as_str());
                            if ui.selectable_label(selected, short).clicked() {
                                self.explorer_sel = Some(f.clone());
                                self.explorer_code = std::fs::read_to_string(f)
                                    .unwrap_or_else(|e| format!("// ошибка чтения {}: {}", f, e));
                                self.explorer_status = format!("Открыт: {}", f);
                            }
                        }
                    });
                });
                ui.separator();
                // Справа — содержимое выбранного файла
                egui::ScrollArea::both().id_source("explorer_code").show(ui, |ui| {
                    ui.add(egui::TextEdit::multiline(&mut self.explorer_code)
                        .code_editor()
                        .desired_width(f32::INFINITY));
                });
            });
        });
        explorer_run
    }

    /// Очистка чата: сбрасывает буфер вывода и память диалога (как /reset) и снимает
    /// маркер стрима, иначе следующий Delta перезаписал бы уже пустой буфер по старому смещению.
    fn clear_chat(&mut self) {
        self.shell.ai_core.clear_memory();
        self.ai_text_area = String::from("VANGUARD CORE: Awaiting input command...\n");
        self.ai_stream_marker = None;
    }

    pub fn send_ai_query(&mut self) {
        let query = self.user_input.trim().to_string();
        self.user_input.clear();
        // Новый пользовательский запрос = свежий бюджет авто-почина: сбрасываем
        // и счётчик, и отложенную попытку (иначе лимит пережил бы чужую задачу).
        // Сброс идёт здесь, а не в send_ai_query_text: тот вызывается и самим
        // авто-почином, и сброс на его пути сделал бы цикл бесконечным.
        self.repair_attempts = 0;
        self.repair_pending = None;
        self.send_ai_query_text(query);
    }

    /// Отправляет готовый запрос: дублирует его эхо в чат, решает, слеш-команда
    /// это или модель, и будит стрим. Общий путь для строки терминала и панели
    /// ИИ — отличается у них только способ достать текст.
    pub fn send_ai_query_text(&mut self, query: String) {
        if query.is_empty() { return; }

        // 1. Дублируем ввод в интерфейс окна (приглашение несёт каталог шелла)
        self.ai_text_area.push_str(&format!("\n{} {}\n", self.shell.term_prompt(), query));

        // `/run` уходит в ядро (фон + лог токеном), остальное — локальный шелл;
        // не-AI ветки (вывод текста, выход) исполняет apply_shell_command —
        // та же логика, что для контекстного меню и проводника.
        if self.try_core_run(&query) {
            return;
        }
        let action = self.shell.handle_command(&query);
        match action {
            ShellAction::AiStreamAllowed => {
                // Если пользователь ввел обычный текст, а не слеш-команду — будим Ви!
                if self.is_ai_streaming {
                    self.ai_text_area.push_str(">> [CORE] Прерывание: Предыдущий нейро-поток еще активен.\n");
                    return;
                }

                self.is_ai_streaming = true;
                // Префикс "V: " добавляет сам execute_ai_action, поэтому здесь не пушим —
                // иначе в чате выйдет "V: V: ..." и лишняя строка перед баннером CORE LNK.

                // Характер Ви захардкожен: поля personality в приложении нет,
                // телеметрия в него не пишет, поэтому шлём фиксированный набор.
                let current_personality = vanguard_os_lib::ai_core::DronePersonality {
                    loyalty: 1.0,       // Максимальная верность системе
                    irritability: 0.1,  // Минимальная раздражительность на старте
                    energy: 1.0,        // Полный заряд батареи/энергии ядра
                };

                // URL/модель/ключ spawn_ai_request читает сам из env (VANGUARD_AI_*).
                // Диалог: запоминаем вопрос ДО отправки, чтобы модель увидела его вместе
                // с предыдущими репликами. Ответ добавляется в check_ai_stream по Finished.
                self.shell.ai_core.push_user(&query);
                // Флаг стопа обнуляется **здесь**, а не по Finished: прошлый
                // стрим мог завершиться и без Cancelled (стоп не успел дойти до
                // границы чанка), и старый флаг убил бы новый поток посреди первого же чанка.
                self.ai_cancel.store(false, Ordering::Relaxed);
                self.ai_stop_pending = false;
                // События уходят в канал, чат читает их в check_ai_stream.
                vanguard_os_lib::ai_core::spawn_ai_request(
                    query,
                    self.shell.ai_core.messages.clone(),
                    current_personality,
                    self.ai_event_tx.clone(),
                    Arc::clone(&self.ai_cancel),
                );
            }
            // Остальное (вывод команды или выход) — та же логика, что у run_shell_command.
            other => self.apply_shell_command(other),
        }
    }

    /// Строит промпт авто-почина из хвоста трейсбека. Полный лог уже лежит в
    /// истории (его туда положил `Executed`), поэтому хвост здесь — страховка:
    /// промпт самодостаточен, даже если историю накрутило.
    fn repair_prompt(log: &str) -> String {
        const TAIL: usize = 800;
        let count = log.chars().count();
        let tail: String = if count > TAIL {
            log.chars().skip(count - TAIL).collect()
        } else {
            log.to_string()
        };
        format!(
            "Твой предыдущий python-скрипт упал. Исправь ошибку и перезапусти исправленный вариант. Ошибка:\n{}",
            tail
        )
    }

    /// Отложенный авто-почин: шлём промпт, только когда текущий стрим точно
    /// завершён и не было Esc. `Executed` приходит из фонового потока и может
    /// обгонять `Finished` — если шлём сразу, запрос отвергнется как «предыдущий
    /// нейро-поток ещё активен». Лимит попыток считается здесь (см. REPAIR_LIMIT).
    fn maybe_fire_repair(&mut self) {
        let Some(prompt) = self.repair_pending.take() else { return };
        if self.is_ai_streaming || self.ai_stop_pending {
            // Стрим ещё идёт или человек нажал Esc — вернуть в очередь и ждать.
            self.repair_pending = Some(prompt);
            return;
        }
        self.repair_attempts += 1;
        self.ai_text_area.push_str(&format!(
            "\n>> [CORE] Авто-почин: попытка {} из {}...\n",
            self.repair_attempts, REPAIR_LIMIT
        ));
        self.send_ai_query_text(prompt);
    }

    /// Отправляет компиляцию Rust в ядро и возвращает управление сразу: `rustc -O`
    /// занимает секунды и единственный из действий ИИ замораживает рендер. Поток
    /// отдельный, `bg_tasks` держит кадр живым до `AiEvent::ActionOutput`.
    ///
    /// Истории диалога сразу отдаём заглушку — сама компиляция в неё не попадает,
    /// иначе медленный `rustc` встал бы в историю уже после новой реплики, а писать
    /// финальный ответ в чат в разгар нового стрима нельзя: маркер бы его перетёр.
    fn dispatch_rust_compile(&mut self, description: &str, code: String) {
        let gen_id: u32 = rand::thread_rng().gen_range(100..1000);
        let ack = format!(
            ">> [ИИ] {}\n>> Компиляция Rust ушла в ядро (vanguard_core), ждём...\n",
            description
        );
        self.shell.ai_core.push_assistant(&ack);
        self.ai_text_area.push_str(&ack);

        let tx = self.ai_event_tx.clone();
        let bg = Arc::clone(&self.shell.bg_tasks);
        bg.fetch_add(1, Ordering::SeqCst);
        // Всё клонируется до spawn: замыкание уходит в 'static-поток, а
        // description — ссылка на локальный action вызывающего.
        let description = description.to_string();
        std::thread::spawn(move || {
            let request = serde_json::to_string(&Request::CompileRust {
                code,
                description,
                gen_id,
            })
            .unwrap_or_default();
            let reply = crate::ipc_client::call(&request);
            let _ = tx.send(AiEvent::ActionOutput(reply.text));
            bg.fetch_sub(1, Ordering::SeqCst);
        });
    }

    /// ⏹ Остановка текущей генерации (кнопка «Стоп» и Esc). Флаг лишь **просит**
    /// поток выйти на границе чанка — терминал разблокируется только по
    /// `AiEvent::Cancelled`, иначе новый запрос мог бы стартовать, пока старый
    /// поток ещё дописывает, и его события перетёрли бы новый превью.
    fn request_ai_stop(&mut self) {
        if !self.is_ai_streaming || self.ai_stop_pending {
            return;
        }
        self.ai_stop_pending = true;
        self.ai_cancel.store(true, Ordering::Relaxed);
        // В чат не пишем: каждый Delta перетирает участок от маркера, строка
        // исчезла бы вместе со следующим чанком. Статус — тостом (живёт сам).
        self.toast("ИИ: останавливаю генерацию…");
    }

    pub fn check_ai_stream(&mut self) {
        // Дренажим канал всегда, а не только пока идёт ответ ИИ: иначе лог
        // фоновой задачи (/run) зависнет в очереди до следующего запроса.
        while let Ok(event) = self.ai_channel_rx.try_recv() {
            match event {
                // Служебный токен (лог подключения, вывод /run или объяснение
                // повтора «thinking израсходовал окно»). Если сейчас идёт ответ ИИ,
                // вставляем ПЕРЕД превью по маркеру: иначе следующий Delta перетёр бы
                // строку своим truncate(marker), и объяснение («почему дважды ждал»)
                // молча исчезло бы — тот же приём, что у ActionOutput/Executed.
                AiEvent::Token(text) => match self.ai_stream_marker {
                    Some(marker) => {
                        self.ai_text_area.insert_str(marker, &text);
                        self.ai_stream_marker = Some(marker + text.len());
                    }
                    None => self.ai_text_area.push_str(&text),
                },

                // Модуль думает (полный thinking): первые чанки reasoning приходят
                // БЕЗ content, и чат молчал бы 10–30 с, выглядя как зависание.
                // Открываем им регион превью — маркер ставится здесь, поэтому первый
                // Delta сотрёт индикатор той же механикой, что и любое превью
                // (truncate(marker)); повторные Thinking отсекаются этим же условием.
                AiEvent::Thinking => {
                    if self.ai_stream_marker.is_none() {
                        self.ai_stream_marker = Some(self.ai_text_area.len());
                        self.ai_text_area.push_str(">> [CORE] Модуль думает...\n");
                    }
                }

                // Тик индикатора: переписываем тот же регион, добавляя счётчик секунд.
                // Статичная строка на 20–40 с читается как зависание, а таймер
                // показывает, что процесс жив. Регион открываем сами, если `Thinking`
                // не приходил: у модели без reasoning-чанков молчание до первого токена
                // тоже ничем не объяснено (холодная загрузка в VRAM ~6 с).
                AiEvent::ThinkingTick(secs) => {
                    // Формулировку выбираем по тому, что уже стоит в регионе: если
                    // `Thinking` открыл его как «думает», так и продолжаем; если тик
                    // открыл его сам (reasoning-чанков не было), остаётся «жду ответа».
                    let thinking = self
                        .ai_stream_marker
                        .map(|m| self.ai_text_area[m..].starts_with(">> [CORE] Модуль думает"))
                        .unwrap_or(false);
                    let marker = *self.ai_stream_marker.get_or_insert(self.ai_text_area.len());
                    self.ai_text_area.truncate(marker);
                    let line = if thinking {
                        format!(">> [CORE] Модуль думает... {} с\n", secs)
                    } else {
                        format!(">> [CORE] Жду ответа от модели... {} с\n", secs)
                    };
                    self.ai_text_area.push_str(&line);
                }

                // Нарастающий превью ответа. Каждый раз заново замещаем участок,
                // начиная с маркера: событие несёт ПОЛНОЕ текущее состояние, поэтому
                // порядок и потери чанков не накапливают ошибку.
                AiEvent::Delta(preview) => {
                    let marker = *self.ai_stream_marker.get_or_insert(self.ai_text_area.len());
                    self.ai_text_area.truncate(marker);
                    // Префикс "V: " дублируем тот же, что вернёт execute_ai_action,
                    // — иначе по готовности ответа вся строка сдвинется вправо на 3 знака.
                    // Пустой превью сюда не приходит: ai_core шлёт Delta только при изменении.
                    self.ai_text_area.push_str("V: ");
                    self.ai_text_area.push_str(&preview);
                }

                // ИИ запросил действие (создать скрипт, ответить текстом) — выполняем через шелл.
                // через шелл и показываем результат в чате.
                AiEvent::ExecuteAction(action) => {
                    // Превью стриминга уже показано — убираем его, чтобы не дублировать
                    // с финальным ответом (иначе в чате будет и обрезок JSON, и текст).
                    if let Some(marker) = self.ai_stream_marker.take() {
                        self.ai_text_area.truncate(marker);
                    }
                    // Компиляция Rust уходит в ядро: rustc -O занимает секунды.
                    if let VanguardAction::CreateScript { language, code, description } = &action {
                        if language.eq_ignore_ascii_case("rust") {
                            self.dispatch_rust_compile(description, code.clone());
                            continue;
                        }
                    }
                    // Остальное (текст, python/bash, системные команды) — локально:
                    // это не тяжело, выносить в ядро незачем. Результат содержит сам
                    // ответ ИИ (или лог создания скрипта).
                    let output = self.shell.execute_ai_action(action);
                    // Ответ уходит и в историю диалога: без него контекст состоял бы
                    // из одных вопросов, и модель не помнила бы, что сама ответила.
                    self.shell.ai_core.push_assistant(&output);
                    self.ai_text_area.push_str(&output);
                }

                // Результат тяжёлой операции из ядра (компиляция Rust). В историю он
                // не идёт — там уже лежит заглушка из ExecuteAction; в чат дописываем,
                // а если пользователь уже начал новый ответ ИИ — вставляем ПЕРЕД его
                // превью (по маркеру), иначе следующий Delta перетёр бы результат.
                AiEvent::ActionOutput(text) => {
                    match self.ai_stream_marker {
                        Some(marker) => {
                            self.ai_text_area.insert_str(marker, &text);
                            self.ai_stream_marker = Some(marker + text.len());
                        }
                        None => self.ai_text_area.push_str(&text),
                    }
                    // Компиляция долгая: результат мог прийти, пока человек
                    // сидел в другом окне, — иначе он увидит его только вернувшись.
                    let short: String = text.chars().take(70).collect();
                    self.toast(format!("Ядро: {}", short));
                }

                // Вывод авто-запущенного python-скрипта. Это замыкает вайбкодинг-цикл:
                // кладём лог (stdout или трейсбек) в историю диалога, чтобы на «почини
                // его» модель увидела реальную ошибку своего прошлого кода и выдала
                // исправление — иначе контекст состоял бы из голых «Создан ID: 553».
                // В чат — как обычное дописывание (не превью), маркер сдвигаем, если
                // параллельно идёт новый ответ (тот же приём, что у ActionOutput).
                AiEvent::Executed { log, failed } => {
                    self.shell.ai_core.push_assistant(&log);
                    match self.ai_stream_marker {
                        Some(marker) => {
                            self.ai_text_area.insert_str(marker, &log);
                            self.ai_stream_marker = Some(marker + log.len());
                        }
                        None => self.ai_text_area.push_str(&log),
                    }
                    // Скрипт упал и лимит попыток не исчерпан → готовим авто-почин.
                    // Откладываем (`repair_pending`), а не шлём сразу: событие приходит
                    // из фонового потока и может обгонять `Finished`, а новый запрос
                    // при живом `is_ai_streaming` был бы отвергнут (см. maybe_fire_repair).
                    if failed
                        && self.repair_attempts < REPAIR_LIMIT
                        && !self.ai_stop_pending
                        && self.repair_pending.is_none()
                    {
                        self.repair_pending = Some(Self::repair_prompt(&log));
                    }
                }

                // Генерация остановлена пользователем. То, что модель успела
                // написать, показываем как обычный ответ (тот же префикс "V: ",
                // что у execute_ai_action), пустой кусок означает «не успело
                // прийти ничего» — вопрос из истории убираем, как при ошибке.
                AiEvent::Cancelled(text) => {
                    if let Some(marker) = self.ai_stream_marker.take() {
                        self.ai_text_area.truncate(marker);
                    }
                    self.is_ai_streaming = false;
                    self.ai_stop_pending = false;
                    self.ai_cancel.store(false, Ordering::Relaxed);
                    if text.is_empty() {
                        if self.shell.ai_core.messages.last().is_some_and(|(role, _)| role == "user") {
                            self.shell.ai_core.messages.pop();
                        }
                        self.ai_text_area
                            .push_str("\n>> [CORE] Генерация остановлена — ответа не получено.\n");
                    } else {
                        // Частичный ответ — в историю тоже: без него модель в
                        // следующий раз увидит вопрос с оборванным ответом.
                        let out = format!("V: {}\n", text);
                        self.shell.ai_core.push_assistant(&out);
                        self.ai_text_area.push_str(&out);
                        self.ai_text_area
                            .push_str(">> [CORE] Генерация остановлена пользователем.\n");
                    }
                    break;
                }

                // Генерация завершена: маркер снимается, терминал разблокируется,
                // а если в чате остался python-код — он сохраняется на диск.
                AiEvent::Finished => {
                    self.ai_stream_marker = None;
                    self.is_ai_streaming = false;
                    // Стоп мог не успеть (или прийти вместе с концом потока) —
                    // иначе он применится к следующему запросу.
                    self.ai_stop_pending = false;
                    self.ai_cancel.store(false, Ordering::Relaxed);
                    if let Some(filename) = self.shell.ai_core.save_code_if_exists(&self.ai_text_area) {
                        self.ai_text_area.push_str(&format!("\n\n[SYSTEM] CODE AUTO-COMPILED: {}", filename));
                    }
                    // Ответ готов. Если ленту не видно (терминал свёрнут или
                    // закрыт, панель не открыта) — сообщаем всплывающим окном,
                    // иначе человек увидит ответ только вернувшись к чату.
                    let chat_hidden =
                        !(self.windows.terminal.is_open && !self.windows.terminal.minimized)
                            && !self.ai_panel_open;
                    if chat_hidden {
                        self.toast("ИИ: ответ готов");
                    }
                    break;
                }

                AiEvent::Error(err_msg) => {
                    // Оборванный превью не оставляем в чате — вместо него уйдёт причина
                    if let Some(marker) = self.ai_stream_marker.take() {
                        self.ai_text_area.truncate(marker);
                    }
                    // Запрос не состоялся — забираем последний вопрос из истории, иначе
                    // модель в следующий раз увидит реплику, на которую никогда не отвечала.
                    if self.shell.ai_core.messages.last().is_some_and(|(role, _)| role == "user") {
                        self.shell.ai_core.messages.pop();
                    }
                    self.ai_text_area.push_str(&format!("\n\n[CRITICAL AI ERROR]: {}", err_msg));
                    self.is_ai_streaming = false;
                    self.ai_stop_pending = false;
                    self.ai_cancel.store(false, Ordering::Relaxed);
                    // Ошибка всплывает всегда — в другом окне ленту не видно.
                    let short: String = err_msg.chars().take(70).collect();
                    self.toast(format!("Ошибка ИИ: {}", short));
                    break;
                }
            }
        }
    }
}

// =========================================================================
// ГЛАВНЫЙ ИНТЕРФЕЙСНЫЙ ЦИКЛ ОБНОВЛЕНИЯ ЭКРАНА СРЕДЫ EFRAME
// =========================================================================
impl eframe::App for VanguardOSApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Геометрия стола и заставки каждый кадр берётся из реального вьюпорта.
        // Раньше тут жили константы 1024×768 — и в развёрнутом или полноэкранном
        // окне панель задач, меню «Пуск» и календарь рисовались бы в углу того
        // же старого размера. Центр логотипа считаем пропорционально опорным
        // 512×284, поэтому на 1024×768 заставка не смещается ни на пиксель.
        let screen = ctx.screen_rect();
        self.win_w = screen.width();
        self.win_h = screen.height();
        self.cx = screen.width() * BASE_CX / BASE_W;
        self.cy = screen.height() * BASE_CY / BASE_H;

        // F11 — полный экран (borderless на текущем мониторе; egui-winit
        // превращает флаг в `Fullscreen::Borderless(None)`). Флаг читаем из
        // вьюпорта, а не храним свой: выйти из фулскрина могут и средства
        // Windows, и тогда собственный флаг врал бы про состояние окна.
        if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
            let full = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!full));
        }

        self.handle_boot_input(ctx);
        self.step_boot_logic();
        self.check_ai_stream();
        // Авто-почин упавшего скрипта: `repair_pending` выставляет `Executed`,
        // шлём только после завершения стрима (см. maybe_fire_repair).
        self.maybe_fire_repair();
        // ⏹ Esc во время генерации = стоп (`request_ai_stop`). Считаем **до**
        // отрисовки окон: панель ИИ и «Файлы» тоже ловят Esc, но при живом
        // стриме приоритет у остановки — второй Esc уже закроет их как обычно.
        // Гейт на `is_ai_streaming` обязателен: без него потреблённый Esc
        // пропал бы и у панели, и у контекстного меню стола в обычном режиме.
        if self.is_ai_streaming
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.request_ai_stop();
        }
        // Ответы IPC проводника — тот же принцип, что у ИИ-стрима: дренируем
        // каждый кадр без условий, иначе результат зависнет в канале до
        // следующего открытия окна «Файлы», а bg_tasks не упадёт.
        self.fs_drain();
        // Диспетчер устройств — тот же безусловный дренаж, что у проводника:
        // ответ обязан дочитаться в том же кадре, иначе bg_tasks залипнет.
        self.devices_drain();
        // 🌐 Ответ опроса сети — тот же безусловный дренаж, что у диспетчера:
        // ответ обязан дочитаться в том же кадре, иначе bg_tasks залипнет.
        self.net_drain();

        // egui уходит в сон, когда нет ввода (все request_repaint() живут в
        // окнах, закрытых по умолчанию). Пока ИИ стримится или крутится
        // фоновая задача (/run), держим кадр живым — иначе лог не дорисуется.
        if self.is_ai_streaming || self.shell.bg_tasks.load(Ordering::Relaxed) > 0 {
            ctx.request_repaint();
        } else if self.boot_stage == BootStage::Desktop {
            // Часы и графики телеметрии на столе идут сами: egui без ввода засыпает,
            // и до этой строки время/график CPU стояли, пока мышь не шевельнёшь.
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        // ⌨️ Горячие клавиши рабочего стола. Проверяем стадию: иначе среагируют ещё
        // на заставке, где стола и поля ввода не существует. Сам список живёт в
        // desktop.rs — здесь только исполняем вернувшиеся намерения.
        if self.boot_stage == BootStage::Desktop {
            let hotkey_intents = self.desktop.handle_hotkeys(ctx);
            for intent in hotkey_intents {
                self.apply_desktop_intent(intent, ctx);
            }
        }

        // 📝 Окно Блокнота (Notes Workspace)
        self.draw_notes_window(ctx);

        // 🟢 Окно Матрицы (Digital Rain Stream)
        self.draw_matrix_window(ctx);

        // 🧹 Окно Очистителя логов и кэша VRAM
        self.draw_cleaner_window(ctx);

        // 🚀 Окно Лаунчера / Реестра ИИ-софта: LAUNCH возвращается наружу и
        // исполняется после show() — /run уйдёт в ядро через try_core_run.
        if let Some(id) = self.draw_apps_window(ctx) {
            self.run_shell_command(&format!("/run {}", id));
        }

        // 🗂 Окно проводника скриптов: список vanguard_gen_*.py слева, их код справа.
        // Запуск возвращается наружу: run_shell_command берёт &mut self целиком,
        // а окно ещё занято borrow'ом, поэтому ID исполняется уже после show().
        if let Some(id) = self.draw_scripts_window(ctx) {
            self.run_shell_command(&format!("/run {}", id));
        }

        // 🗂 Окно «Файлы»: настоящий проводник по всем дискам. Список и
        // редактор перечитываются по клику, а не каждый кадр; сами вызовы идут
        // в фоне (см. app/fs_explorer.rs), здесь только рисование окна.
        self.draw_fs_window(ctx);

        // 🖥️ Диспетчер устройств: реальная аппаратура, опрос кнопкой «Обновить».
        self.draw_devices_window(ctx);

        // 🌐 Окно «Сеть»: адаптеры/IP/Wi-Fi — тот же отложенный запрос,
        // что у диспетчера; первое открытие опрашивает ядро само.
        self.draw_networks_window(ctx);

        // 🧬 Окно самообучения: журнал своих диалогов → QLoRA-дообучение модели.
        self.draw_trainer_window(ctx);

        // ⚙️ Окно настроек: бэкенд ИИ и автозапуск демона Ollama.
        self.draw_settings_window(ctx);

        // 🧠 ИИ-терминал и 📊 Монитор системы — появились с переходом на оконный
        // хром Windows 11: терминал больше не врезан в стол, а монитор заменил
        // виджеты, раньше висевшие прямо на обоях.
        self.draw_terminal_window(ctx);
        self.draw_monitor_window(ctx);
        // 📊 «Таблица» строго после терминала: её проверка клавиш сетки
        // (sheets_keys) гейтится на фокусе, и «Пуск → фокус терминала» из
        // focus_input_pending должен примениться ДО этой проверки — иначе
        // Enter/стрелки уехали бы в сетку фонового окна.
        self.draw_sheets_window(ctx);

        // 📄 «Документ» — Кофис, этап 2. Своих глобальных клавиш у него нет:
        // весь ввод идёт в TextEdit, который сам их обрабатывает, поэтому
        // порядок относительно терминала не критичен (в отличие от «Таблицы»).
        self.draw_document_window(ctx);

        // ✦ Панель ИИ справа: поверх окон и панели задач. Свой порядок ввода
        // у неё внутри (Ctrl+Space и Esc она ловит сама), окнам ничего не мешает.
        self.draw_ai_panel(ctx);

        // 🔔 Уведомления — последними, чтобы перекрыть любое окно.
        self.draw_toasts(ctx);

        // 📝 Автосохранение блокнота: пишем только когда текст менялся. На каждый
        // символ — лишняя запись, а полагаться на on_exit нельзя: выход через /exit —
        // это process::exit(0), eframe до конца не доходит.
        if self.notes_dirty {
            self.notes_dirty = false;
            if let Err(e) = std::fs::write(NOTES_FILE, &self.notes_text) {
                // Ошибку показываем вне стрима: маркер в check_ai_stream
                // перезаписал бы этот текст.
                if !self.is_ai_streaming {
                    self.ai_text_area.push_str(&format!("[NOTES] не удалось сохранить заметки: {}\n", e));
                }
            }
        }

        // 🖥️ Рендеринг Центрального макета (Переключение Заставка / Стол)
        egui::CentralPanel::default().show(ctx, |ui| {
            if self.boot_stage != BootStage::Desktop {
                ctx.request_repaint();
                self.draw_boot_screen(ui.painter());
            } else {
                // Стол целиком живёт в desktop.rs: обои, иконки, контекстное меню,
                // центрированная панель задач и меню «Пуск». Он не владеет ни окнами,
                // ни шеллом, ни чатом — берёт к ним доступ через DesktopHost (набор
                // заимствований на один кадр) и возвращает намерения, которые мы
                // исполняем ниже. Так раскладка не тянет за собой &mut self.
                // Меню «Пуск» показывает свежие скрипты: перечисляем их только пока
                // меню открыто, чтобы не гонять glob каждый кадр.
                if self.desktop.start_open {
                    self.recent_scripts = recent_scripts_scan();
                    // Установленные приложения — секция «Все приложения».
                    self.apps_menu = apps::scan_apps("apps")
                        .into_iter()
                        .map(|a| (a.manifest.id, a.manifest.name, a.manifest.icon))
                        .collect();
                }
                let mut host = DesktopHost {
                    win_w: self.win_w,
                    win_h: self.win_h,
                    windows: &mut self.windows,
                    backend_online: self.backend_alive.load(Ordering::Relaxed),
                    net_online: self.net_online.load(Ordering::Relaxed),
                    is_ai_streaming: self.is_ai_streaming,
                    bg_tasks: self.shell.bg_tasks.load(Ordering::Relaxed),
                    recent_scripts: &self.recent_scripts,
                    apps: &self.apps_menu,
                };
                let intents = self.desktop.draw(ui, ctx, &mut host);
                // host держит заимствования полей self, но его последнее использование —
                // строка выше: NLL заканчивает их там же, поэтому явный drop() был
                // бессмыслен (clippy: drop_non_drop — у DesktopHost нет Drop).
                for intent in intents {
                    self.apply_desktop_intent(intent, ctx);
                }
            }
        });
    }
}
