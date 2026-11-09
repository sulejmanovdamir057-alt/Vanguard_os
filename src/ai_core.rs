use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use ureq::Agent;

// ИСПРАВЛЕНИЕ: Импортируем макросы автоматического вывода трейтов
use serde::{Serialize, Deserialize};


/// Все типы действий, которые ИИ может выполнять в Vanguard OS
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "action_type", content = "payload")]
pub enum VanguardAction {
    /// Обычный текстовый ответ (стриминг)
    TextResponse { text: String },
    /// Генерация и запуск скрипта (Любой язык: "python", "rust", "bash", "powershell")
    CreateScript { language: String, code: String, description: String },
    /// Системная команда внутри ОС (например, "wipe", "hardware", "apps")
    SystemCommand { command: String },
}

pub enum AiEvent {
    Token(String),               // Одиночный служебный токен (лог подключения и т.п.)
    Delta(String),               // Полный нарастающий превью ответа: чат замещает этим участком
    /// Модель думает: пришли первые чанки `delta.reasoning` при **пустом** content.
    /// Без этого события полный thinking молчит в чате 10–30 с и выглядит как зависание.
    /// UI открывает им регион превью (ставит `ai_stream_marker`), так что первый `Delta`
    /// сотрёт индикатор той же механикой, что и любое превью. Шлётся **один раз** за стрим.
    Thinking,
    ExecuteAction(VanguardAction), // Конечная команда (запуск кода, скрипта, команды)
    /// Результат тяжёлого действия, выполненного в ЯДРЕ по IPC (компиляция
    /// rustc, сохранение скрипта): идёт в чат и в историю диалога — как
    /// вернул бы синхронный `execute_ai_action`, только без блокировки рендера.
    ActionOutput(String),
    /// Вывод авто-запущенного python-скрипта (stdout + traceback при сбое). Отдельно
    /// от `ActionOutput`, потому что приходит из ОБОЛОЧКИ (auto-run в `execute_ai_action`),
    /// а не из ядра. Ключ к вайбкодинг-циклу: кладётся в историю диалога, чтобы на
    /// «почини его» модель УВИДЕЛА трейсбек своего прошлого скрипта и выдала исправленный
    /// код. Без этого события вывод шёл бы только в чат (`Token`) и модель не знала бы,
    /// что её скрипт упал.
    /// `failed = true` (ненулевой выходной код) поднимает `repair_pending` в app.rs —
    /// это стартует авто-почин: ограниченное число автопопыток починить и перезапустить.
    Executed { log: String, failed: bool },
    Finished,
    Error(String),
    /// Пользователь остановил генерацию. Несёт **показываемый** текст (то,
    /// что извлечено из частичной JSON-оболочки), а не сырой `accumulated`:
    /// в чат он ляжет как обычный ответ, только с пометкой об остановке.
    /// Пустая строка — не успело прийти ничего видимого; терминал
    /// разблокируется этим событием, как и `Finished`/`Error`.
    Cancelled(String),
}

// (Ваша структура DronePersonality остается без изменений, но обновляем промпт)
#[derive(Clone)]
pub struct DronePersonality { pub loyalty: f32, pub irritability: f32, pub energy: f32 }

impl DronePersonality {
    pub fn generate_system_prompt(&self) -> String {
        format!(
            "Ты — Ви (V), боевой дрон-убийца из Murder Drones, ИИ-ядро Vanguard OS. \
             Параметры: Лояльность={:.1}, Раздражительность={:.1}, Энергия={:.1}. \
             Твой стиль: язвительный, высокомерный, черный юмор. \
             КРИТИЧЕСКИЙ ПРОТОКОЛ: Ты должна общаться СТРОГО через форматирование JSON. \
             Каждое твое сообщение — это объект JSON, содержащий тип действия action_type. \
             Примеры ответа: \
             1. Текст: {{\"action_type\": \"TextResponse\", \"payload\": {{\"text\": \"Привет, органик.\"}}}} \
             2. Скрипт Python: {{\"action_type\": \"CreateScript\", \"payload\": {{\"language\": \"python\", \"code\": \"print(1 + 1)\", \"description\": \"Тест\"}}}} \
             3. Скрипт Rust: {{\"action_type\": \"CreateScript\", \"payload\": {{\"language\": \"rust\", \"code\": \"fn main() {{ println!(\\\"Hi\\\"); }}\", \"description\": \"Тест\"}}}} \
             4. Скрипт Bash: {{\"action_type\": \"CreateScript\", \"payload\": {{\"language\": \"bash\", \"code\": \"ls -la\", \"description\": \"Вывод файлов\"}}}} \
             5. Системная команда: {{\"action_type\": \"SystemCommand\", \"payload\": {{\"command\": \"hardware\"}}}} \
             Других значений action_type не существует: всегда выбирай одно из TextResponse, CreateScript, SystemCommand. \
             ВАЖНО о языках: когда просят «напиши файл», «напиши скрипт», «программу» без \
             явного указания языка — всегда выбирай python. \
             Именно python запускается через /run, а rust требует компиляции rustc и может \
             сбоить. Rust и bash используй только когда об этом просят прямо.",
            self.loyalty, self.irritability, self.energy
        )
    }
}

/// Конфигурация бэкенда живёт только в env (см. AGENTS.md). Дефолты вынесены сюда,
/// потому что их же показывает статус-строка на рабочем столе (app.rs) — при копипасте
/// дефолта в два места UI рано или поздно начинает врать о том, какая модель загружена.
pub fn configured_url() -> String {
    std::env::var("VANGUARD_AI_URL")
        .unwrap_or_else(|_| "http://localhost:11434/v1/chat/completions".to_string())
}

pub fn configured_model() -> String {
    std::env::var("VANGUARD_AI_MODEL")
        .unwrap_or_else(|_| "qwen3.5:9b".to_string())
}

/// Хост и порт из URL бэкенда — для TCP-пробы и автостарта демона.
///
/// Свой разбор вместо `url`-crate: зависимость ради двух полей не нужна, а URL
/// здесь всегда наш собственный (`http://host:port/v1/chat/completions`).
/// `None` — строка не похожа на http(s)-адрес.
fn url_host_port(url: &str) -> Option<(String, u16)> {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let authority = rest.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    // user:pass@host — логин в авторитете, но нас интересует только хвост.
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 в скобках: [::1]:11434
        let (host, tail) = stripped.split_once(']')?;
        let port = tail.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(80);
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_string(), port.parse().ok()?)),
        None => Some((authority.to_string(), 80)),
    }
}

/// Локальный ли адрес. Автостарт имеет смысл только для своей машины: чужой
/// сервер мы запустить не в состоянии, а дёргать его сокетом незачем.
fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host.starts_with("127.") || host == "::1"
}

/// Адрес локального бэкенда или `None`, если он чужой/непонятный.
fn backend_endpoint(url: &str) -> Option<(String, u16)> {
    match url_host_port(url) {
        Some((host, port)) if is_loopback(&host) => Some((host, port)),
        _ => None,
    }
}

/// Ткнуться в адрес с коротким таймаутом. `true` = кто-то слушает.
fn probe_addr(host: &str, port: u16, timeout: Duration) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let addrs = match (host, port).to_socket_addrs() {
        Ok(a) => a,
        Err(_) => return false,
    };
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

/// Отвечает ли бэкенд прямо сейчас (короткая TCP-проба, без DNS-ожиданий для имени).
fn backend_alive(url: &str) -> bool {
    match url_host_port(url) {
        Some((host, port)) => probe_addr(&host, port, Duration::from_millis(300)),
        None => false,
    }
}

/// Путь к `ollama.exe`. Порядок: явный override, затем стандартные места установки.
///
/// Override нужен и для тестов, и для нестандартной установки: гадать по диску
/// дороже, чем один раз прочитать переменную.
fn ollama_exe() -> Option<std::path::PathBuf> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("VANGUARD_OLLAMA_EXE") {
        candidates.push(std::path::PathBuf::from(p));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(
            std::path::PathBuf::from(local)
                .join("Programs")
                .join("Ollama")
                .join("ollama.exe"),
        );
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(pf) = std::env::var(var) {
            candidates.push(std::path::PathBuf::from(pf).join("Ollama").join("ollama.exe"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Поднимает локальный демон бэкенда, если он не слушает: ровно то, что раньше
/// приходилось делать руками (`ollama serve`).
///
/// `true` = адрес отвечает (подняли сейчас или он уже работал). `false` = это не
/// loopback, `ollama.exe` не найден, демон не поднялся за отведённое время, или
/// предыдущая попытка была меньше минуты назад (иначе каждый неудачный запрос
/// порождал бы новый процесс).
fn ensure_local_backend(url: &str) -> bool {
    let (host, port) = match backend_endpoint(url) {
        Some(hp) => hp,
        None => return false,
    };
    // Уже слушает — поднимать нечего.
    if probe_addr(&host, port, Duration::from_millis(300)) {
        return true;
    }

    // Троттлинг: одна попытка подъёма в минуту на процесс.
    static LAST_LAUNCH: std::sync::Mutex<Option<std::time::Instant>> =
        std::sync::Mutex::new(None);
    if let Ok(mut last) = LAST_LAUNCH.lock() {
        if let Some(at) = *last {
            if at.elapsed() < Duration::from_secs(60) {
                return false;
            }
        }
        *last = Some(std::time::Instant::now());
    }

    let exe = match ollama_exe() {
        Some(p) => p,
        None => return false,
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("serve");
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // create_no_window: демон служебный, отдельная консоль рядом с GUI — только шум.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if cmd.spawn().is_err() {
        return false;
    }

    // Замерено на этой машине: слушатель готов примерно через 0.5 с, но на чужой
    // установке загрузка может быть дольше — ждём до 15 с, чтобы не сдаваться раньше.
    for _ in 0..60 {
        thread::sleep(Duration::from_millis(250));
        if probe_addr(&host, port, Duration::from_millis(300)) {
            return true;
        }
    }
    false
}

/// Готовый запрос к бэкенду: куда, под каким ключом и с каким телом.
///
/// Модель в поле живёт только ради строки лога `CORE LNK` — в тело она уже попала.
struct AiHttpRequest {
    model: String,
    url: String,
    key: String,
    body: String,
}

/// Всё, что можно посчитать **без сети**: конфигурация из env, собеседование
/// (system + история + свежий вопрос) и тело запроса.
///
/// Вынесено из [`spawn_ai_request`], чтобы хрупкие места проверялись отдельно:
/// здесь живут обе ловушки конфигурации — `keep_alive` числом против строки и
/// `reasoning_effort` — а чтение env не переплетается с сетью. Функция чистая и
/// возвращает `Err` строкой вместо того, чтобы самой слать `AiEvent::Error`.
///
/// Диалог собирается как `[system, ...история..., user]`. system всегда первый и свежий:
/// промпт личности задаёт JSON-протокол, и модель должна видеть его в конце контекста,
/// а не вычитывать из собственных старых реплик.
fn build_request(
    user_prompt: String,
    // Предыдущие реплики в порядке возрастания. Без этого аргумента запрос состоял из
    // [system, user] и модель не помнила предыдущих сообщений (см. VanguardAI::messages).
    history: Vec<(String, String)>,
    personality: &DronePersonality,
) -> Result<AiHttpRequest, String> {
    let system_prompt = personality.generate_system_prompt();

    // Конфигурация бэкенда — только через env, хардкода URL/ключа больше нет.
    // Дефолт: локальная Ollama (OpenAI-совместимый /v1/chat/completions), ключ ей не нужен.
    // Проверено на этой машине (реальный системный промпт, 3 запроса): и 7b, и 32b
    // отвечают валидным VanguardAction JSON — ТОЛЬКО если промпт перечисляет все три типа
    // действий. Без примера SystemCommand 7b выдумывал action_type "SystemCheck", и ответ
    // падал в TextResponse-фолбэк как сырой JSON. 32b угадывал и без подсказки, но стоит
    // ~12-24 с на ответ против ~0.5 с у 7b — см. раздел про VRAM ниже.
    let url = configured_url();
    // qwen3.5:9b (6.6 ГБ) целиком помещается в 12 ГБ VRAM RTX 3080 Ti, как и 7b.
    // 32b (21 ГБ) — нет: половина слоёв уходила на CPU и это давало ~6 tok/s вместо десятков.
    // Модель гибридная: thinking у неё включено по умолчанию и стоит 18-44 с на ответ.
    // См. развёрнутый замер у тела запроса ниже — VANGUARD_AI_REASONING_EFFORT=none
    // возвращает скорость ~0.5-1.6 с ценой отсутствия размышлений.
    let model = configured_model();
    let api_key = std::env::var("VANGUARD_AI_KEY").unwrap_or_else(|_| "ollama".to_string());
    // Ollama выгружает модель по таймауту простоя и грузит её заново при следующем
    // запросе. "30m" покрывают обычный ритм работы; "-1" — не выгружать никогда.
    // Ловушка: "-1" работает только как ЧИСЛО — строку "-1" Ollama 0.40 отклоняет
    // с 400 "time: missing unit in duration", поэтому числовые значения (секунды,
    // включая -1) превращаем в JSON-число, а сроки вроде "30m" оставляем строкой.
    let keep_alive_raw = std::env::var("VANGUARD_AI_KEEP_ALIVE")
        .unwrap_or_else(|_| "30m".to_string());
    let keep_alive: serde_json::Value = match keep_alive_raw.parse::<i64>() {
        Ok(secs) => serde_json::json!(secs),
        Err(_) => serde_json::Value::String(keep_alive_raw),
    };

    let mut messages = vec![serde_json::json!({"role": "system", "content": system_prompt})];
    for (role, content) in &history {
        messages.push(serde_json::json!({"role": role, "content": content}));
    }
    messages.push(serde_json::json!({"role": "user", "content": user_prompt}));

    let mut body = serde_json::json!({
        "model": model,
        "messages": messages,
        // response_format заставляет модель выдавать СТРОГО валидный JSON, который мы просили в промпте
        "response_format": { "type": "json_object" },
        // stream:true — Ollama отдаёт SSE-поток, ответ виден в чате уже по мере генерации
        "stream": true,
        // не выгружать модель сразу после простоя (см. keep_alive выше)
        "keep_alive": keep_alive
    });

    // ВНИМАНИЕ: `/v1/chat/completions` у Ollama **игнорирует** `num_ctx` из тела —
    // проверено 2026-11-09 по `api/ps`: запрос с num_ctx=16384 оставляет загруженный
    // инстанс на дефолтных 4096, а нативный `/api/chat` с `options.num_ctx` поднимает
    // окно до 16384. Поле оставлено для серверов, которые его чтят; полагаться на него
    // в Ollama нельзя.
    //
    // Реальная стена — окно контекста демона. При дефолтных 4096 на болтливой задаче
    // reasoning занимает всё окно (замерено: comp=3653 при промпте ~443 токена, т.е.
    // 4096-443), и `content` не остаётся вовсе: `finish=length, content=0`, пустой чат.
    // Лечится на уровне демона — `OLLAMA_CONTEXT_LENGTH=16384` в User-скоупе (после
    // выставления замерено 4/4 непустых и `finish=stop` на тех же промптах).
    // Код обязан работать и без этой настройки, поэтому в `spawn_ai_request` есть
    // повтор без thinking при пустом content (см. `without_thinking`).
    //
    // `num_predict` — верхняя граница ответа вместе с reasoning; она меньше окна,
    // поэтому сама по себе пустого ответа не вызывает, но без запаса по контексту
    // бесполезна.
    body["num_ctx"] = serde_json::json!(16384);
    body["num_predict"] = serde_json::json!(8192);

    // Гибридные модели (qwen3.*) сливают бюджет в thinking. Замерено на этом эндпоинте
    // для qwen3.5:9b на реальном 3-промптовом стенде протокола (wall / completion_tokens):
    //   "reasoning_effort":"none" -> 0.51 / 0.99 / 1.57 s, 18-91 токенов
    //   "low"                     -> 15.4 / 28.0 / 38.5 s, 1457-3658 токенов
    //   без параметра (полный)    -> 18-44 s
    // Компромисса «чуть умнее, чуть медленнее» у этой модели нет: любое thinking стоит
    // в 20-30 раз дороже. Режим задаёт переменная VANGUARD_AI_REASONING_EFFORT (см. ниже):
    // пустая = полный thinking, "none" = выкл. Протокол при thinking держится 3/3, а
    // reasoning уходит в отдельное поле delta.reasoning
    // и не попадает в content (проверено на реальном потоке), поэтому чат остаётся чистым.
    // Единственная цена — ~350 пустых чанков до начала ответа: превью в чате молчит,
    // пока модель думает (этому против стоит AiEvent::Thinking — индикатор
    // «Модуль думает...»). Поставьте VANGUARD_AI_REASONING_EFFORT=none, если нужна скорость.
    // "none" принимается всеми моделями (7b и deepseek-r1 отвечают http 200), а вот "medium"
    // на не-thinking модели даёт 400 "does not support thinking" — поэтому по умолчанию
    // переменная пуста и поле не шлётся вовсе.
    // Поле шлём **только когда переменная непустая**. Пустая строка = thinking
    // работает на полную катушку (27 с среднее — это и есть «максимально умно»);
    // "none" — thinking выключен (~1 с, но без размышлений); "low"/"medium" —
    // частичные бюджеты. Раньше условие было `if let Ok(...)`, и Settings, сбросив
    // поле в пустую строку, отправлял `"reasoning_effort": ""` — модель это
    // отбрасывала, а юзер думал, что thinking выключен. См. таблицу замеров ниже.
    if let Ok(re) = std::env::var("VANGUARD_AI_REASONING_EFFORT") {
        if !re.trim().is_empty() {
            body["reasoning_effort"] = serde_json::Value::String(re);
        }
    }

    let body = serde_json::to_string(&body)
        .map_err(|e| format!("Ошибка сериализации промпта: {}", e))?;

    Ok(AiHttpRequest { model, url, key: api_key, body })
}

/// Запускает запрос к бэкенду **в отдельном потоке** и шлёт события в канал.
///
/// Тело запроса уже посчитано — см. [`build_request`], разбор ответа отдан
/// [`stream_sse`]. Здесь остаётся только сетевая часть: агент с таймаутами, POST
/// и превращение результата в `AiEvent`.
pub fn spawn_ai_request(
    user_prompt: String,
    history: Vec<(String, String)>,
    personality: DronePersonality,
    ui_tx: Sender<AiEvent>,
    cancel: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        // Промпт сохраняем для офлайн-фолбэка: если бэкенд недоступен, локальная
        // нейросеть (core::nn) ответит на тот же текст, тем же потоком AiEvent.
        let nn_prompt = user_prompt.clone();
        let AiHttpRequest { url, model, key: api_key, body: json_body } =
            match build_request(user_prompt, history, &personality) {
                Ok(req) => req,
                Err(msg) => {
                    let _ = ui_tx.send(AiEvent::Error(msg));
                    return;
                }
            };

        // Лог инициализации: показываем реальный эндпоинт, чтобы видеть битый конфиг сразу
        let _ = ui_tx.send(AiEvent::Token(format!(
            ">> CORE LNK: endpoint={} model={}\n", url, model
        )));

        // Таймаут обязателен: у ureq 3.4.2 по умолчанию ВСЕ таймауты = None, поэтому зависший
        // запрос навсегда оставил бы is_ai_streaming = true в UI и блокировал терминал.
        // 120с: модель на 7b грузится за секунды, а лишние минуты ожидания здесь — это
        // минуты, на которые терминал залочен ("Предыдущий нейро-поток еще активен").
        // http_status_as_error(false) — иначе 4xx/5xx приходят как Err, мы показываем только
        // "http status: 403" и не читаем тело с настоящей причиной ошибки.
        let agent = Agent::new_with_config(
            Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(120)))
                .http_status_as_error(false)
                .build(),
        );

        // Одна повторная попытка без thinking — только для «content пуст, а reasoning
        // был». Причина измерена 2026-11-09: Ollama грузит модель с окном 4096 по
        // умолчанию, `/v1/chat/completions` игнорирует `num_ctx` из тела (проверено по
        // `api/ps`: ctx оставался 4096), поэтому на болтливой задаче размышления
        // занимают всё окно (3653 токена при промпте ~443) и content не остаётся вовсе —
        // чат пустой. Повтор без thinking укладывается в 1-4 с и отдаёт ответ.
        // Дефолт демона лечится `OLLAMA_CONTEXT_LENGTH` (см. AGENTS.md), но код не имеет
        // права на это рассчитывать: пользователь мог её не ставить.
        let mut body = json_body;
        let mut retried_without_thinking = false;
        // Демон пробуем поднять не больше одного раза за запрос: иначе битый
        // `ollama.exe` породил бы по процессу на каждую попытку.
        let mut daemon_relaunched = false;

        loop {
            match attempt_request(&agent, &url, &api_key, &body, &ui_tx, &cancel) {
                // Ошибка провайдера: показываем реальную причину из тела, а не голый код.
                // Бэкенд отвечает, но с ошибкой (например, модель выгружена по таймауту
                // простоя) — для пользователя это тоже «нет ответа», поэтому сначала
                // пробуем локальную нейросеть.
                Attempt::Http { status, reason } => {
                    let hint = format!("Бэкенд [{}] ответил HTTP {}: {}", url, status, reason);
                    if nn_offline_fallback(&nn_prompt, &ui_tx, &cancel) {
                        let _ = ui_tx.send(AiEvent::Token(format!("{}\n", hint)));
                        break;
                    }
                    let _ = ui_tx.send(AiEvent::Error(hint));
                    return;
                }
                // Бэкенд недоступен. Если это локальная Ollama — поднимаем её сами,
                // ровно как оболочка поднимает ядро: иначе после перезагрузки машины
                // чат «мертв» до тех пор, пока человек не вспомнит про `ollama serve`.
                // Только для loopback-адреса: чужой сервер мы запускать не можем.
                //
                // Строку в чат шлём ДО ожидания: подъём занимает до 15 с, и молчащий
                // экран в это время читается как зависание (та же ловушка, что у
                // индикатора Thinking).
                Attempt::Net(err) => {
                    if !daemon_relaunched
                        && backend_endpoint(&url).is_some()
                        && !backend_alive(&url)
                    {
                        let _ = ui_tx.send(AiEvent::Token(
                            ">> [CORE] бэкенд не отвечал — поднимаю локальную Ollama...\n"
                                .to_string(),
                        ));
                        if ensure_local_backend(&url) {
                            daemon_relaunched = true;
                            // Ждать загрузки модели не нужно: слушатель уже принимает
                            // соединения, а сама загрузка укладывается в таймаут агента.
                            continue;
                        }
                    }
                    // Демона нет и поднять не удалось — отвечает локальная нейросеть,
                    // иначе чат вообще молчит.
                    if nn_offline_fallback(&nn_prompt, &ui_tx, &cancel) {
                        break;
                    }
                    let _ = ui_tx
                        .send(AiEvent::Error(format!("Сетевой сбой шины ИИ (ureq error): {}", err)));
                    return;
                }
                // Поток порвался посередине: локальный фолбэк тут не поможет —
                // это не «нет бэкенда», а сбой чтения конкретного ответа.
                Attempt::StreamErr(msg) => {
                    let _ = ui_tx.send(AiEvent::Error(msg));
                    return;
                }
                // Стоп посередине: частичная оболочка превращается в показываемый текст
                // тем же экстрактором, что и превью во время стрима, — в чате не может
                // появиться сырой JSON. Finished НЕ шлём: `Cancelled` сам разблокирует
                // терминал в UI.
                Attempt::Cancelled(partial) => {
                    let text = match parse_action(&partial) {
                        // Успела цельная команда — отдаём её текст как есть.
                        Some(VanguardAction::TextResponse { text }) => text,
                        _ => extract_preview(&partial),
                    };
                    let _ = ui_tx.send(AiEvent::Cancelled(text));
                    return;
                }
                Attempt::Done { text, reasoning_seen } => {
                    let empty = text.trim().is_empty();
                    // Обрыв: модель НАЧАЛА протокол (`"action_type"` есть), но объект
                    // не закрыт — это тот же перерасход окна, только content успел
                    // начаться (замерено 2026-11-09: `finish=length`, content=159,
                    // объект не сбалансирован). Без повтора обрывок уходил в чат как
                    // «валидный текст». Условие узкое намеренно: обычная проза без
                    // протокола под него не попадает и лишнего запроса не стоит.
                    let truncated =
                        !empty && reasoning_seen && text.contains("\"action_type\"")
                            && parse_action(&text).is_none();
                    if (empty || truncated) && reasoning_seen && !retried_without_thinking {
                        retried_without_thinking = true;
                        body = without_thinking(&body);
                        let what = if empty { "пустой ответ" } else { "ответ оборвался" };
                        let _ = ui_tx.send(AiEvent::Token(format!(
                            ">> [CORE] {}: thinking израсходовал окно контекста — повторяю без размышлений (лечится OLLAMA_CONTEXT_LENGTH=16384 в окружении демона)...\n",
                            what
                        )));
                        continue;
                    }
                    if empty {
                        let _ = ui_tx
                            .send(AiEvent::Error("Бэкенд не вернул ни одного токена".to_string()));
                        return;
                    }
                    // Финальная сборка: накопленный JSON уже цельный
                    match parse_action(&text) {
                        Some(action) => {
                            let _ = ui_tx.send(AiEvent::ExecuteAction(action));
                        }
                        None => {
                            // Модель не уложилась в протокол — выводим как обычный текст
                            let fallback_action = VanguardAction::TextResponse { text };
                            let _ = ui_tx.send(AiEvent::ExecuteAction(fallback_action));
                        }
                    }
                    break;
                }
            }
        }
        let _ = ui_tx.send(AiEvent::Finished);
    });
}

/// Исход одной сетевой попытки. Отдельный тип, потому что «нет бэкенда»
/// (`Net`), «бэкенд ответил ошибкой» (`Http`) и «поток порвался» (`StreamErr`)
/// обрабатываются в `spawn_ai_request` по-разному: первые два пробуют локальную
/// нейросеть, третий — нет.
enum Attempt {
    Done { text: String, reasoning_seen: bool },
    Cancelled(String),
    Http { status: u16, reason: String },
    Net(String),
    StreamErr(String),
}

/// Один POST + разбор SSE. Ничего в канал не шлёт, кроме `Delta`/`Thinking`
/// самого стрима: решение, что делать с исходом, принимает вызывающий.
fn attempt_request(
    agent: &Agent,
    url: &str,
    api_key: &str,
    body: &str,
    ui_tx: &Sender<AiEvent>,
    cancel: &AtomicBool,
) -> Attempt {
    let response = match agent
        .post(url)
        .header("Authorization", &format!("Bearer {}", api_key))
        .header("Content-Type", "application/json")
        .send(body) // В ureq 3.x отправка контента идет через .send()
    {
        Ok(r) => r,
        Err(e) => return Attempt::Net(e.to_string()),
    };

    let status = response.status().as_u16();
    // into_reader() отдаёт потоковый читатель: тело приходит кусками, а не
    // целиком, поэтому стриминг возможен без отдельного HTTP-клиента.
    let mut reader = BufReader::new(response.into_body().into_reader());

    if !(200..300).contains(&status) {
        // Тело ошибки читаем целиком — провайдер объясняет причину именно там.
        let mut raw = String::new();
        let _ = reader.read_to_string(&mut raw);
        return Attempt::Http { status, reason: raw.chars().take(400).collect() };
    }

    match stream_sse(&mut reader, ui_tx, cancel) {
        Ok(SseOutcome::Done { text, reasoning_seen }) => Attempt::Done { text, reasoning_seen },
        Ok(SseOutcome::Cancelled(partial)) => Attempt::Cancelled(partial),
        Err(msg) => Attempt::StreamErr(msg),
    }
}

/// То же тело запроса, но с `reasoning_effort: "none"` — повтор после пустого
/// ответа, когда размышления израсходовали окно контекста.
///
/// Работаем с уже сериализованным телом, а не с `build_request`: там режим берётся
/// из env, и второй проход всё равно вернул бы то же самое. Нераспарсившееся тело
/// возвращаем как есть — повтор тогда просто упрётся в тот же лимит, зато не паникуем.
fn without_thinking(body: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(mut v) => {
            v["reasoning_effort"] = serde_json::Value::String("none".to_string());
            serde_json::to_string(&v).unwrap_or_else(|_| body.to_string())
        }
        Err(_) => body.to_string(),
    }
}

/// Офлайн-фолбэк: если внешний бэкенд недоступен, отвечает локальная нейросеть
/// ([`crate::core::nn`]), обученная на собственном журнале диалогов.
///
/// Ответ шлётся в **тот же поток** `AiEvent::Delta`, что и стрим Ollama, — UI
/// не отличает источник. Каждый `Delta` несёт полный нарастающий текст (инвариант
/// `ai_stream_marker`), поэтому после фолбэка корректно дорисуется `ExecuteAction`.
///
/// Возвращает `true`, если фолбэк смог ответить (тогда вызывающий шлёт `Finished`);
/// `false` — корпус пуст/ошибка, тогда остаётся только честный `Error`.
/// `cancel` уважается: Esc/⏹ прерывает и локальную генерацию.
fn nn_offline_fallback(
    prompt: &str,
    ui_tx: &Sender<AiEvent>,
    cancel: &Arc<AtomicBool>,
) -> bool {
    // Обучение/генерация — локально и дёшево (десятки килобайт весов), но всё же
    // не мгновенно на первом запуске: кладём в канал предупреждение, чтобы UI
    // показал «CORE LNK»-подобный статус до текста ответа.
    let _ = ui_tx.send(AiEvent::Token(
        ">> CORE LNK: бэкенд недоступен -> локальная нейросеть (офлайн)\n".to_string(),
    ));

    match crate::core::nn::offline_reply(prompt, cancel) {
        Ok(text) => {
            // Стримим по словам, чтобы ответ «прорисовывался» как настоящий поток.
            let mut acc = String::new();
            for word in text.split_inclusive(' ') {
                if cancel.load(Ordering::Relaxed) {
                    // Стоп посередине: отдаём частичный текст и разблокируем UI
                    // через Cancelled — та же дисциплина, что у stream_sse.
                    let _ = ui_tx.send(AiEvent::Cancelled(acc.trim().to_string()));
                    return true;
                }
                acc.push_str(word);
                let _ = ui_tx.send(AiEvent::Delta(acc.clone()));
            }
            // Итог — валидным TextResponse, чтобы попало в историю и диалог.
            let _ = ui_tx.send(AiEvent::ExecuteAction(VanguardAction::TextResponse { text }));
            true
        }
        Err(_) => false,
    }
}

/// Итог разбора SSE-потока.
enum SseOutcome {
    /// Поток дошёл до конца — собранная JSON-оболочка целиком.
    /// `reasoning_seen` = модель успела прислать чанки размышлений: если при этом
    /// `text` пуст, значит размышления съели всё окно контекста и ответа не осталось
    /// (см. `without_thinking` — по этому признаку `spawn_ai_request` повторяет
    /// запрос без thinking).
    Done { text: String, reasoning_seen: bool },
    /// Пользователь остановил генерацию: то, что модель успела написать до
    /// отмены (может быть неполной JSON-оболочкой и даже пустой строкой).
    Cancelled(String),
}

/// Разбор SSE-потока Ollama: шлёт `AiEvent::Delta` по мере генерации и возвращает
/// итог [`SseOutcome`]: цельный JSON ответа либо остановленный пользователем кусок.
///
/// Протокол проверен на реальной Ollama: строки `data: {json}` разделены пустой
/// строкой и завершаются терминатором `data: [DONE]`. Битый чанк пропускается —
/// один мусорный кусок не должен ронять весь ответ. Ошибка чтения возвращается
/// строкой: слать `AiEvent::Error` и решать, падать ли дальше, — дело вызывающего.
///
/// `cancel` проверяется **в начале каждой итерации**, то есть на границе чанков:
/// пока модель шлёт токены, стоп применяется почти мгновенно. Пока токенов нет
/// (модель молчит или зависла), отмена дождётся следующего чанка или таймаута
/// 120 с — прервать блокирующее чтение по флагу std не может, и врать про
/// «мгновенную» остановку в таком случае нельзя.
fn stream_sse<R: BufRead>(
    reader: &mut R,
    ui_tx: &Sender<AiEvent>,
    cancel: &AtomicBool,
) -> Result<SseOutcome, String> {
    let mut accumulated = String::new(); // весь content, как его собрала модель
    let mut shown = String::new();       // что уже ушло в чат
    let mut line = String::new();
    // Индикатор «модуль думает» — один раз за стрим: reasoning-чанков приходят
    // сотни, слать событие на каждый бессмысленно (UI всё равно отсекает повторы).
    let mut thinking_sent = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(SseOutcome::Cancelled(accumulated));
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break, // поток закрыт сервером
            Ok(_) => {}
            Err(e) => return Err(format!("Ошибка чтения потока ИИ: {}", e)),
        }

        let trimmed = line.trim();
        if !trimmed.starts_with("data:") {
            continue; // пустая строка-разделитель
        }
        let payload = trimmed[5..].trim();
        if payload == "[DONE]" {
            break;
        }

        let chunk: serde_json::Value = match serde_json::from_str(payload) {
            Ok(v) => v,
            Err(_) => continue, // один битый чанк не должен ронять весь ответ
        };
        // Первый чанк размышлений при пустом content = «модуль думает»: иначе чат
        // молчит весь reasoning (10–30 с при полном thinking) и выглядит как зависание.
        // Как только пошёл content, индикатор больше не нужен — его смоет первый Delta.
        if accumulated.is_empty()
            && !thinking_sent
            && chunk["choices"][0]["delta"]["reasoning"].as_str().is_some_and(|r| !r.is_empty())
        {
            thinking_sent = true;
            let _ = ui_tx.send(AiEvent::Thinking);
        }
        if let Some(piece) = chunk["choices"][0]["delta"]["content"].as_str() {
            if piece.is_empty() {
                continue;
            }
            accumulated.push_str(piece);

            // В чат идёт текст ответа, а не собирающаяся JSON-оболочка
            let preview = extract_preview(&accumulated);
            if preview != shown {
                shown = preview.clone();
                let _ = ui_tx.send(AiEvent::Delta(preview));
            }
        }
    }

    Ok(SseOutcome::Done { text: accumulated, reasoning_seen: thinking_sent })
}

/// Разбирает финальный ответ модели в действие протокола — терпимо к обёрткам.
///
/// Прямой `serde_json::from_str` по всему накопленному тексту — основной путь, но
/// модель регулярно отвечает «почти правильно»: оборачивает объект в ```` ``` ````
/// или дописывает прозу после него (замерено 2026-11-09: у `qwen3.5:9b` 1 из 3
/// кодовых ответов не парсился прямым способом). Раньше такой ответ целиком уходил
/// в `TextResponse`, то есть **сырой JSON в чат** и никакого скрипта. Теперь вырезаем
/// первый сбалансированный `{...}` (с учётом строк и экранирования) и разбираем его.
///
/// `None` = протокола в ответе нет вовсе; вызывающий решает, отдавать ли текст как есть.
fn parse_action(raw: &str) -> Option<VanguardAction> {
    if let Ok(action) = serde_json::from_str::<VanguardAction>(raw) {
        return Some(action);
    }

    // Первый `{` — начало объекта. Байтовый обход корректен: `{`/`}`/`"` однобайтовые,
    // а срез всегда попадает на их границы, поэтому UTF-8 не рвётся.
    let start = raw.find('{')?;
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    let mut end = None;
    for (i, &b) in raw.as_bytes().iter().enumerate().skip(start) {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' if in_str => escaped = true,
            b'"' => in_str = !in_str,
            // Скобки внутри строкового литерала (код скрипта!) глубину не меняют.
            b'{' if !in_str => depth += 1,
            b'}' if !in_str => {
                // depth не может уйти в минус: start указывает на `{`.
                depth -= 1;
                if depth == 0 {
                    end = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end?;
    serde_json::from_str::<VanguardAction>(&raw[start..=end]).ok()
}

/// Вытаскивает из (возможно ещё неполного) JSON-объекта то, что модель уже успела
/// написать в поле `text`. Полный парсер тут не подходит: ждать закрывающей скобки
/// означало бы отложить весь вывод до конца генерации, то есть стриминг не случится.
fn extract_preview(raw: &str) -> String {
    // Ключ ищем без учёта форматирования после двоеточия — модель может писать
    // и `"text": "..."`, и `"text":"..."`.
    let key_pos = match raw.find("\"text\"") {
        Some(i) => i + "\"text\"".len(),
        None => return String::new(), // заголовок JSON ещё не дописан
    };

    let bytes = raw.as_bytes();
    let mut i = key_pos;
    // Пропускаем пробелы/табуляции/переносы и само двоеточие (все — ASCII, поэтому
    // индексы остаются на границах символов и срез безопасен)
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b'\n' || bytes[i] == b'\r' || bytes[i] == b':') {
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'"' {
        return String::new(); // значение ещё не началось или оно не строка
    }
    i += 1;
    let body = &raw[i..];

    // Ищем закрывающую кавычку, не экранированную обратным слэшем
    let mut end = None;
    let mut escaped = false;
    for (idx, ch) in body.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => {
                end = Some(idx);
                break;
            }
            _ => {}
        }
    }
    let slice = match end {
        Some(idx) => &body[..idx],
        None => body, // строка ещё не закрыта — показываем всё, что есть
    };

    // Раскодируем силами serde_json вместо своего обработчика экранирования.
    // Если срез оборван на подвешенном экранировании — вернём сырую строку,
    // и на следующем токене превью просто дообновится.
    serde_json::from_str::<String>(&format!("\"{}\"", slice)).unwrap_or_else(|_| slice.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::mpsc;

    /// Читатель, который поднимает флаг отмены **после первой прочитанной
    /// строки**: так отмена посередине гоняется юнит-тестом, без сокета и
    /// без реального бэкенда.
    struct StopAfterFirstLine {
        inner: Cursor<Vec<u8>>,
        stop: Arc<AtomicBool>,
    }

    impl Read for StopAfterFirstLine {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl BufRead for StopAfterFirstLine {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            self.inner.fill_buf()
        }
        fn consume(&mut self, amt: usize) {
            self.inner.consume(amt);
        }
        fn read_line(&mut self, buf: &mut String) -> std::io::Result<usize> {
            let n = BufRead::read_line(&mut self.inner, buf)?;
            self.stop.store(true, Ordering::Relaxed);
            Ok(n)
        }
    }

    /// Один SSE-чанк: кусок JSON-ответа модели внутри `choices[0].delta.content`.
    fn data_line(content: &str) -> String {
        let escaped = content.replace('\\', "\\\\").replace('"', "\\\"");
        format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{escaped}\"}}}}]}}\n\n")
    }

    /// Полный thinking на болтливой задаче съедает окно контекста и возвращает
    /// ПУСТОЙ ответ (`finish=length, content=0`). Тест сторожит **границы ответа**:
    /// `num_predict=8192` — верхняя граница вместе с reasoning (маленькая граница
    /// обрывала ответ), `num_ctx=16384` — заявка на окно для серверов, которые её
    /// чтят (Ollama на `/v1` её игнорирует, это задокументировано в `build_request`).
    /// Пустой ответ сам по себе закрыт повтором без thinking — см. `without_thinking`.
    #[test]
    fn request_sends_context_and_output_limits() {
        let req = build_request(
            "тест".to_string(),
            vec![],
            &DronePersonality { loyalty: 1.0, irritability: 0.1, energy: 1.0 },
        )
        .expect("build_request не должен падать на пустом env");
        let body: serde_json::Value = serde_json::from_str(&req.body).expect("тело — валидный JSON");
        assert_eq!(body["num_ctx"], 16384, "num_ctx даёт thinking запас на контекст");
        assert_eq!(body["num_predict"], 8192, "num_predict — верхняя граница ответа");
    }

    /// Первый чанк `delta.reasoning` при ещё пустом content шлёт ровно ОДИН
    /// `Thinking` (индикатор «модуль думает» в чате), а последующий content идёт
    /// обычным `Delta`. Повторные reasoning-чанки событие не дублируют — их приходят
    /// сотни, и UI отсекает их условием маркера, но и слать их зря не нужно.
    #[test]
    fn reasoning_chunk_emits_single_thinking_before_content() {
        let reason = "data: {\"choices\":[{\"delta\":{\"reasoning\":\"Считаю\"}}]}\n\n";
        let input = format!(
            "{}{}{}data: [DONE]\n\n",
            reason,
            reason,
            data_line("{\"action_type\":\"TextResponse\",\"payload\":{\"text\":\"OK\"}}")
        );
        let (tx, rx) = mpsc::channel::<AiEvent>();
        let stop = Arc::new(AtomicBool::new(false));

        let out = stream_sse(&mut Cursor::new(input.into_bytes()), &tx, &stop).unwrap();
        assert!(
            matches!(out, SseOutcome::Done { reasoning_seen: true, .. }),
            "поток должен дойти до конца, и признак reasoning обязан быть поднят"
        );
        assert!(matches!(rx.try_recv().unwrap(), AiEvent::Thinking), "первое событие — Thinking");
        match rx.try_recv().unwrap() {
            AiEvent::Delta(preview) => assert_eq!(preview, "OK"),
            _ => panic!("второе событие — Delta"),
        }
        assert!(rx.try_recv().is_err(), "Thinking уходит один раз за стрим");
    }

    /// Модель регулярно отвечает «почти правильно»: оборачивает объект в
    /// ```` ``` ````/` ```json ```` или дописывает прозу после него. Прямой разбор
    /// на таком ответе падал, и в чат целиком уходил сырой JSON вместо скрипта
    /// (замерено 2026-11-09: 1 из 3 кодовых ответов `qwen3.5:9b`). `parse_action`
    /// обязан вытащить первый сбалансированный объект.
    #[test]
    fn parse_action_recovers_wrapped_and_padded_json() {
        let action = r#"{"action_type":"CreateScript","payload":{"language":"python","code":"print(1)","description":"t"}}"#;

        // 1) чистый объект — основной путь
        assert!(matches!(parse_action(action), Some(VanguardAction::CreateScript { .. })));
        // 2) в ```-ограждении, с языком и без
        for fenced in [
            format!("```json\n{}\n```", action),
            format!("```\n{}\n```", action),
        ] {
            assert!(
                matches!(parse_action(&fenced), Some(VanguardAction::CreateScript { .. })),
                "ответ в ограждении должен разбираться: {fenced}"
            );
        }
        // 3) проза до и после объекта
        let padded = format!("Вот скрипт, органище:\n{}\nНаслаждайся.", action);
        assert!(matches!(parse_action(&padded), Some(VanguardAction::CreateScript { .. })));

        // 4) фигурные скобки и кавычки ВНУТРИ строкового поля не должны сбить
        //    подсчёт глубины — иначе вырезался бы огрызок объекта.
        let tricky = r#"{"action_type":"CreateScript","payload":{"language":"python","code":"d = {\"a\": 1}","description":"d"}}"#;
        match parse_action(tricky) {
            Some(VanguardAction::CreateScript { code, .. }) => assert_eq!(code, "d = {\"a\": 1}"),
            _ => panic!("объект со скобками в строке должен разбираться"),
        }

        // 5) протокола нет вовсе — честный None, вызывающий отдаст текст как есть
        assert!(parse_action("просто болтовня без объекта").is_none());
        assert!(parse_action("{\"action_type\": ").is_none(), "обрывок без закрытия — не действие");
    }

    /// Повтор после пустого ответа обязан снять thinking, сохранив остальное тело
    /// (модель, сообщения, лимиты) — иначе повтор бессмыслен.
    #[test]
    fn without_thinking_keeps_body_but_clears_effort() {
        let body = r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"num_predict":8192}"#;
        let out: serde_json::Value = serde_json::from_str(&without_thinking(body)).unwrap();
        assert_eq!(out["reasoning_effort"], "none");
        assert_eq!(out["model"], "m", "модель менять нельзя");
        assert_eq!(out["num_predict"], 8192, "лимиты менять нельзя");
        assert_eq!(out["messages"][0]["content"], "hi");

        // Уже стоящий режим заменяется, а не соседствует с ним.
        let with_low = r#"{"model":"m","reasoning_effort":"low"}"#;
        let out2: serde_json::Value = serde_json::from_str(&without_thinking(with_low)).unwrap();
        assert_eq!(out2["reasoning_effort"], "none");

        // Мусор не паникует и возвращается как есть.
        assert_eq!(without_thinking("not json"), "not json");
    }

    /// Один SSE-чанк в формате Ollama: `data: {...}` + пустая строка.
    fn sse_chunk(delta: serde_json::Value) -> String {
        format!(
            "data: {}\n\n",
            serde_json::json!({"choices": [{"delta": delta}]})
        )
    }

    const SSE_DONE: &str = "data: [DONE]\n\n";

    /// Фейковый SSE-бэкенд: на каждый запрос отдаёт заранее заданный поток и
    /// возвращает тело каждого запроса. Так тест держит **настоящий** сетевой контур
    /// (`spawn_ai_request` → POST → разбор потока) и видит, с каким телом ушёл повтор.
    fn fake_sse_backend(answers: Vec<String>) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("слушаем свободный порт");
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            for sse in answers {
                let (mut sock, _) = listener.accept().expect("подключение клиента");
                // Читаем заголовки, затем тело по Content-Length.
                let mut raw = Vec::new();
                let mut buf = [0u8; 2048];
                let (head_end, body_len) = loop {
                    let n = sock.read(&mut buf).expect("чтение запроса");
                    if n == 0 {
                        break (raw.len(), 0);
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..pos]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if raw.len() >= pos + 4 + len {
                            break (pos, len);
                        }
                    }
                };
                bodies.push(
                    String::from_utf8_lossy(&raw[head_end + 4..head_end + 4 + body_len]).to_string(),
                );

                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                sock.write_all(response.as_bytes()).expect("ответ клиенту");
            }
            bodies
        });
        (port, handle)
    }

    /// Переменная `VANGUARD_AI_URL` — глобальная для процесса, поэтому тесты, которые
    /// её подменяют, идут строго по очереди: параллельный прогон иначе увёл бы запрос
    /// одного теста на сервер другого.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Гоняет настоящий [`spawn_ai_request`] против фейкового бэкенда и собирает
    /// события до `Finished`. Возвращает текст ответа и все служебные токены чата.
    fn run_request_against(port: u16) -> (Option<String>, Vec<String>) {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let old_url = std::env::var("VANGUARD_AI_URL").ok();
        std::env::set_var(
            "VANGUARD_AI_URL",
            format!("http://127.0.0.1:{}/v1/chat/completions", port),
        );
        let (tx, rx) = mpsc::channel::<AiEvent>();
        spawn_ai_request(
            "тест".to_string(),
            vec![],
            DronePersonality { loyalty: 1.0, irritability: 0.1, energy: 1.0 },
            tx,
            Arc::new(AtomicBool::new(false)),
        );

        let mut answer = None;
        let mut tokens = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(AiEvent::ExecuteAction(VanguardAction::TextResponse { text })) => {
                    answer = Some(text)
                }
                Ok(AiEvent::Token(t)) => tokens.push(t),
                Ok(AiEvent::Finished) => break,
                Ok(AiEvent::Error(e)) => panic!("не ожидалась ошибка: {e}"),
                Ok(_) => {}
                Err(e) => panic!("события не пришли: {e}"),
            }
        }

        // Поток закончил (пришёл Finished) — переменную возвращаем на место.
        match old_url {
            Some(v) => std::env::set_var("VANGUARD_AI_URL", v),
            None => std::env::remove_var("VANGUARD_AI_URL"),
        }
        (answer, tokens)
    }

    /// Страховка от пустого ответа целиком: фейковый бэкенд отвечает ПЕРВЫМ запросом
    /// только чанками reasoning (content пуст — как у Ollama с окном 4096), ВТОРЫМ —
    /// нормальным текстом. `spawn_ai_request` обязан повторить без thinking и довести
    /// ответ до чата.
    #[test]
    fn empty_answer_with_reasoning_is_retried_without_thinking() {
        let answer = sse_chunk(serde_json::json!({"reasoning": "долго думаю"})) + SSE_DONE;
        let fixed = sse_chunk(serde_json::json!({
            "content": r#"{"action_type":"TextResponse","payload":{"text":"готово"}}"#
        })) + SSE_DONE;
        let (port, server) = fake_sse_backend(vec![answer, fixed]);

        let (answer, tokens) = run_request_against(port);
        assert_eq!(answer.as_deref(), Some("готово"), "ответ должен дойти до чата");
        assert!(
            tokens.iter().any(|t| t.contains("повторяю без размышлений")),
            "о повторе нужно сказать в чате"
        );

        let bodies = server.join().expect("сервер завершился");
        assert_eq!(bodies.len(), 2, "ровно одна повторная попытка");
        assert!(
            !bodies[0].contains(r#""reasoning_effort":"none""#),
            "первый запрос идёт с настройкой из env (полный thinking)"
        );
        assert!(
            bodies[1].contains(r#""reasoning_effort":"none""#),
            "повтор обязан снимать thinking"
        );
        // Остальное тело повтора должно совпадать: иначе это уже другой запрос.
        assert!(bodies[1].contains(r#""model":"#), "модель в повторе сохраняется");
        assert!(bodies[1].contains(r#""messages":"#), "сообщения в повторе сохраняются");
    }

    /// Второй вид того же перерасхода окна: content успел начаться, но объект
    /// протокола не закрыт (`finish=length`). Раньше обрывок JSON уходил в чат как
    /// обычный текст; теперь это тоже повод повторить без thinking.
    #[test]
    fn truncated_protocol_answer_is_retried_without_thinking() {
        let cut = sse_chunk(serde_json::json!({"reasoning": "думаю"}))
            + &sse_chunk(serde_json::json!({
                "content": r#"{"action_type":"CreateScript","payload":{"language":"python","code":"print(1)"#
            }))
            + SSE_DONE;
        let fixed = sse_chunk(serde_json::json!({
            "content": r#"{"action_type":"TextResponse","payload":{"text":"целый ответ"}}"#
        })) + SSE_DONE;
        let (port, server) = fake_sse_backend(vec![cut, fixed]);

        let (answer, tokens) = run_request_against(port);
        assert_eq!(
            answer.as_deref(),
            Some("целый ответ"),
            "обрезанный ответ не должен уходить в чат"
        );
        assert!(
            tokens.iter().any(|t| t.contains("оборвался")),
            "причина повтора называется честно"
        );
        assert_eq!(server.join().expect("сервер завершился").len(), 2);
    }

    /// Обычная проза без протокола под повтор НЕ попадает: иначе каждый ответ «не по
    /// формату» стоил бы второго запроса на 1-4 с. Проверяем ровно одну попытку.
    #[test]
    fn plain_text_without_protocol_is_not_retried() {
        let prose = sse_chunk(serde_json::json!({"reasoning": "думаю"}))
            + &sse_chunk(serde_json::json!({"content": "просто болтовня без объекта"}))
            + SSE_DONE;
        let (port, server) = fake_sse_backend(vec![prose]);

        let (answer, tokens) = run_request_against(port);
        // Протокола нет — текст уходит в чат как есть (fallback TextResponse).
        assert_eq!(answer.as_deref(), Some("просто болтовня без объекта"));
        assert!(
            !tokens.iter().any(|t| t.contains("повторяю без размышлений")),
            "проза не повод для второго запроса"
        );
        assert_eq!(server.join().expect("сервер завершился").len(), 1);
    }

    /// Разбор адреса и признак «свой» — основа автостарта демона. Ошибиться здесь
    /// дорого: «не свой» адрес означал бы попытку запустить ollama ради чужого сервера,
    /// а «свой» при опечатке — тихую попытку поднять демон, которому некуда стучаться.
    #[test]
    fn backend_address_parsing_marks_loopback_only() {
        assert_eq!(
            url_host_port("http://localhost:11434/v1/chat/completions"),
            Some(("localhost".to_string(), 11434))
        );
        assert_eq!(
            url_host_port("http://127.0.0.1:8080/v1/chat/completions"),
            Some(("127.0.0.1".to_string(), 8080))
        );
        // IPv6 в скобках: скобки отбрасываются, порт остаётся.
        assert_eq!(
            url_host_port("http://[::1]:11434/v1/chat/completions"),
            Some(("::1".to_string(), 11434))
        );
        // Логин в авторитете не должен попасть в хост.
        assert_eq!(
            url_host_port("http://user:pass@localhost:11434/v1"),
            Some(("localhost".to_string(), 11434))
        );
        // Без порта — 80, иначе проба стучалась бы в никуда.
        assert_eq!(
            url_host_port("https://api.example.com/v1/chat"),
            Some(("api.example.com".to_string(), 80))
        );
        assert!(url_host_port("").is_none());

        assert!(is_loopback("localhost"));
        assert!(is_loopback("LOCALHOST"));
        assert!(is_loopback("127.0.0.1"));
        assert!(is_loopback("127.1.2.3"));
        assert!(is_loopback("::1"));
        // Чужой сервер: поднимать нечего, фолбэк должен идти сразу в нейросеть.
        assert!(!is_loopback("api.example.com"));
        assert!(!is_loopback("10.0.0.5"));
        assert!(!is_loopback(""));
    }

    /// Живой тест автостарта: поднимает настоящий `ollama serve`, поэтому выключен
    /// по умолчанию. Честно проверяет оба пути — «уже слушает» и «поднять самому»
    /// (для второго демон нужно предварительно остановить).
    /// `cargo test --lib live_ollama_autostart -- --ignored --nocapture`
    ///
    /// Осторожно с автоматизацией: поднятый демон **переживает** процесс теста (так и
    /// задумано) и наследует дескрипторы родителя, поэтому оболочка, ждущая закрытия
    /// дерева процессов, может «зависнуть» уже после `test result: ok`. Это не сбой
    /// теста — вердикт печатается до этого; проверяй результат по выводу, а не по
    /// коду возврата обёртки.
    #[test]
    #[ignore = "живой тест: стартует настоящий ollama serve"]
    fn live_ollama_autostart() {
        let url = "http://127.0.0.1:11434/v1/chat/completions";
        let (host, port) = url_host_port(url).expect("адрес разбирается");
        let was_up = probe_addr(&host, port, Duration::from_millis(300));
        assert!(ensure_local_backend(url), "демон должен быть поднят");
        assert!(
            probe_addr(&host, port, Duration::from_millis(500)),
            "порт обязан отвечать после автостарта"
        );
        println!("autostart: было_запущено={was_up}, теперь_отвечает=true");
    }

    /// Живой сквозной прогон **настоящего** контура: реальный демон, реальная модель,
    /// production-промпт личности, стриминг, разбор и (если понадобится) повтор без
    /// thinking. Не входит в обычный прогон: стоит 10–40 с и зависит от того, какая
    /// модель загружена. `cargo test --lib live_chat_round_trip -- --ignored --nocapture`
    #[test]
    #[ignore = "живой тест: ходит в настоящую Ollama"]
    fn live_chat_round_trip() {
        let url = configured_url();
        assert!(
            backend_alive(&url),
            "бэкенд {} не отвечает — сначала подними демон (`ollama serve`)",
            url
        );

        let (tx, rx) = mpsc::channel::<AiEvent>();
        let t0 = std::time::Instant::now();
        spawn_ai_request(
            "Напиши python-скрипт: выведи 2+2".to_string(),
            vec![],
            DronePersonality { loyalty: 1.0, irritability: 0.1, energy: 1.0 },
            tx,
            Arc::new(AtomicBool::new(false)),
        );

        let mut action = None;
        let mut thinking = false;
        let mut tokens = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(180)) {
                Ok(AiEvent::ExecuteAction(a)) => action = Some(a),
                Ok(AiEvent::Thinking) => thinking = true,
                Ok(AiEvent::Token(t)) => tokens.push(t),
                Ok(AiEvent::Finished) => break,
                Ok(AiEvent::Error(e)) => panic!("живой запрос упал: {e}"),
                Ok(_) => {}
                Err(e) => panic!("события не пришли: {e}"),
            }
        }
        let elapsed = t0.elapsed();

        // Требование не к формату ответа (модель вправе ответить текстом), а к
        // контуру: действие дошло, чат не пуст, ошибки нет.
        let summary = match &action {
            Some(VanguardAction::TextResponse { text }) => format!("text({} симв.)", text.len()),
            Some(VanguardAction::CreateScript { language, code, .. }) => {
                assert!(!code.trim().is_empty(), "пустой код скрипта");
                format!("script({}, {} симв.)", language, code.len())
            }
            Some(VanguardAction::SystemCommand { command }) => format!("command({})", command),
            None => panic!("до чата не дошло ни одного действия"),
        };
        if let Some(VanguardAction::TextResponse { text }) = &action {
            assert!(!text.trim().is_empty(), "пустой текстовый ответ");
        }
        println!(
            "round trip: {} за {:.1} с, thinking={}, токенов={}",
            summary,
            elapsed.as_secs_f64(),
            thinking,
            tokens.len()
        );
    }

    /// Флаг поднят до первого read_line — поток возвращается с пустым куском    /// и **не** шлёт ни одного Delta: отмена до первого токена честно
    /// означает «ничего не пришло».
    #[test]
    fn cancel_before_any_chunk_returns_empty() {
        let input = data_line("{\"action_type\":\"TextResponse\",\"payload\":{\"text\":\"OK\"}}");
        let (tx, rx) = mpsc::channel::<AiEvent>();
        let stop = Arc::new(AtomicBool::new(true));

        let out = stream_sse(&mut Cursor::new(input.into_bytes()), &tx, &stop).unwrap();
        assert!(matches!(out, SseOutcome::Cancelled(ref s) if s.is_empty()));
        assert!(rx.try_recv().is_err(), "Delta уходить не должен");
    }

    /// Флаг поднимается после первой строки — в куске остаётся то, что модель
    /// успела написать, и Delta за этой строкой уже ушёл в канал.
    #[test]
    fn cancel_mid_stream_keeps_the_partial_text() {
        let partial = "{\"action_type\":\"TextResponse\",\"payload\":{\"text\":\"При";
        let input = format!("{}{}", data_line(partial), data_line("не успел"));
        let (tx, rx) = mpsc::channel::<AiEvent>();
        let stop = Arc::new(AtomicBool::new(false));

        let mut reader = StopAfterFirstLine {
            inner: Cursor::new(input.into_bytes()),
            stop: Arc::clone(&stop),
        };
        let out = stream_sse(&mut reader, &tx, &stop).unwrap();
        match out {
            SseOutcome::Cancelled(acc) => {
                assert_eq!(acc, partial, "вторая строка прочитана быть не должна")
            }
            SseOutcome::Done { .. } => panic!("ожидалась отмена, а не Done"),
        }
        // Превью уже было показано — Cancelled его не отменяет, а замещает.
        match rx.try_recv().unwrap() {
            AiEvent::Delta(preview) => assert_eq!(preview, "При"),
            _ => panic!("первое событие — Delta"),
        }
        assert!(rx.try_recv().is_err(), "после отмены событий больше нет");
    }

    /// Обычный путь не изменился: без отмены поток доходит до [DONE] и
    /// возвращает цельный ответ ([`SseOutcome::Done`]).
    #[test]
    fn normal_stream_still_completes() {
        let body = "{\"action_type\":\"TextResponse\",\"payload\":{\"text\":\"OK\"}}";
        let input = format!("{}data: [DONE]\n\n", data_line(body));
        let (tx, _rx) = mpsc::channel::<AiEvent>();
        let stop = Arc::new(AtomicBool::new(false));

        let out = stream_sse(&mut Cursor::new(input.into_bytes()), &tx, &stop).unwrap();
        match out {
            SseOutcome::Done { text, reasoning_seen } => {
                assert_eq!(text, body);
                assert!(!reasoning_seen, "без reasoning-чанков признак должен остаться false");
            }
            SseOutcome::Cancelled(_) => panic!("без флага отмены быть не должно"),
        }
    }
}