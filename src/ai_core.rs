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

    // КОНТЕКСТ — а не кап, решает, вернёт ли полный thinking пустой ответ.
    // Замерено живьём 2026-10-29 A/B на реальном 1313-символьном промпте production,
    // qwen3.5:9b, полный thinking, 3 кодовых запроса:
    //   БЕЗ num_ctx (дефолт Ollama) + num_predict=2048 -> 2/3 непустых, 17.7 с,
    //     один ответ `finish=length, content=0` (пустой чат): размышления упирались
    //     в дефолтное окно контекста и вытесняли content.
    //   num_ctx=16384 + num_predict=8192            -> 3/3 непустых, 7.1 с, все валидны.
    // Т.е. стена — это `num_ctx`, а не `num_predict`: reasoning съедал дефолтное окно,
    // и content просто не помещался. С запасом по контексту модель додумывает и успевает
    // НАПИСАТЬ ответ, причём быстрее (без «упирания в стену»). Поэтому шлём и то, и другое.
    // Ollama при необходимости клампает num_ctx под максимум модели — лишнего не бывает.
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

        match agent.post(url.as_str())
            .header("Authorization", &format!("Bearer {}", api_key))
            .header("Content-Type", "application/json")
            .send(json_body) // В ureq 3.x отправка контента идет через .send()
        {
            Ok(response) => {
                let status = response.status().as_u16();
                // into_reader() отдаёт потоковый читатель: тело приходит кусками, а не
                // целиком, поэтому стриминг возможен без отдельного HTTP-клиента.
                let mut reader = BufReader::new(response.into_body().into_reader());

                // Ошибка провайдера: читаем тело целиком, чтобы показать реальную причину
                if !(200..300).contains(&status) {
                    let mut raw = String::new();
                    let _ = reader.read_to_string(&mut raw);
                    let reason: String = raw.chars().take(400).collect();
                    // Бэкенд отвечает, но с ошибкой (например, модель выгружена
                    // по таймауту простоя) — для пользователя это тоже «нет ответа».
                    // Пробуем локальную нейросеть; причину HTTP всё равно показываем.
                    let hint = format!("Бэкенд [{}] ответил HTTP {}: {}", url, status, reason);
                    if nn_offline_fallback(&nn_prompt, &ui_tx, &cancel) {
                        let _ = ui_tx.send(AiEvent::Token(format!("{}\n", hint)));
                        let _ = ui_tx.send(AiEvent::Finished);
                        return;
                    }
                    let _ = ui_tx.send(AiEvent::Error(hint));
                    return;
                }

                // Разбор потока — отдельная функция: протокол Ollama проверяется сам по себе.
                match stream_sse(&mut reader, &ui_tx, &cancel) {
                    Err(msg) => {
                        let _ = ui_tx.send(AiEvent::Error(msg));
                        return;
                    }
                    // Стоп посередине: частичная оболочка превращается в
                    // показываемый текст тем же экстрактором, что и превью
                    // во время стрима, — в чате не может появиться сырой JSON.
                    // Finished НЕ шлём: обе ветки ниже — конец события, а
                    // `Cancelled` сам разблокирует терминал в UI.
                    Ok(SseOutcome::Cancelled(partial)) => {
                        let text = match serde_json::from_str::<VanguardAction>(&partial) {
                            // Успела цельная команда — отдаём её текст как есть.
                            Ok(VanguardAction::TextResponse { text }) => text,
                            _ => extract_preview(&partial),
                        };
                        let _ = ui_tx.send(AiEvent::Cancelled(text));
                        return;
                    }
                    Ok(SseOutcome::Done(accumulated)) => {
                        if accumulated.is_empty() {
                            let _ = ui_tx
                                .send(AiEvent::Error("Бэкенд не вернул ни одного токена".to_string()));
                            return;
                        }
                        // Финальная сборка: накопленный JSON уже цельный
                        match serde_json::from_str::<VanguardAction>(&accumulated) {
                            Ok(action) => {
                                let _ = ui_tx.send(AiEvent::ExecuteAction(action));
                            }
                            Err(_) => {
                                // Модель не уложилась в протокол — выводим как обычный текст
                                let fallback_action = VanguardAction::TextResponse { text: accumulated };
                                let _ = ui_tx.send(AiEvent::ExecuteAction(fallback_action));
                            }
                        }
                    }
                }
            }
            Err(e) => {
                // Бэкенд недоступен (демон не запущен / сеть мертва) — пробуем
                // локальную нейросеть, иначе чат вообще молчит. См. ветку ниже.
                if nn_offline_fallback(&nn_prompt, &ui_tx, &cancel) {
                    let _ = ui_tx.send(AiEvent::Finished);
                    return;
                }
                let _ = ui_tx.send(AiEvent::Error(format!("Сетевой сбой шины ИИ (ureq error): {}", e)));
            }
        }
        let _ = ui_tx.send(AiEvent::Finished);
    });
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
    Done(String),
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

    Ok(SseOutcome::Done(accumulated))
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

    /// Полный thinking упирается в дефолтное окно контекста Ollama и возвращает
    /// ПУСТОЙ ответ (`finish=length, content=0`): размышления съедают контекст и
    /// вытесняют content. Стена — `num_ctx`, а не `num_predict` (замерено A/B
    /// 2026-10-29: без num_ctx 2/3 пустых, с num_ctx=16384 — 3/3). Регрессионный
    /// тест: убрав эти два поля, мы молча вернём баг «пустого чата» при «максимально
    /// умно» (см. раздел про гибридные модели в AGENTS.md).
    #[test]
    fn request_sends_context_headroom_for_thinking() {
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
        assert!(matches!(out, SseOutcome::Done(_)), "поток должен дойти до конца");
        assert!(matches!(rx.try_recv().unwrap(), AiEvent::Thinking), "первое событие — Thinking");
        match rx.try_recv().unwrap() {
            AiEvent::Delta(preview) => assert_eq!(preview, "OK"),
            _ => panic!("второе событие — Delta"),
        }
        assert!(rx.try_recv().is_err(), "Thinking уходит один раз за стрим");
    }

    /// Флаг поднят до первого read_line — поток возвращается с пустым куском
    /// и **не** шлёт ни одного Delta: отмена до первого токена честно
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
            SseOutcome::Done(_) => panic!("ожидалась отмена, а не Done"),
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
            SseOutcome::Done(acc) => assert_eq!(acc, body),
            SseOutcome::Cancelled(_) => panic!("без флага отмены быть не должно"),
        }
    }
}