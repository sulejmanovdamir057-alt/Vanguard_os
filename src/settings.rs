//! Настройки оболочки: файл на диске, применение через env и запуск демона Ollama.
//!
//! Окно «Настройки» (`app.rs::draw_settings_window`) редактирует [`AppSettings`];
//! файл лежит рядом с остальными артефактами `vanguard_*` и закрыт в `.gitignore`.
//!
//! Применение = `std::env::set_var`, потому что `ai_core::spawn_ai_request` читает
//! окружение **на каждый запрос** (а не один раз при старте). Поэтому правка в окне
//! действует немедленно, без перезапуска — это и есть весь трюк.
//!
//! Вторая половина модуля — поднятие `ollama serve`: на этой машине Ollama не в
//! автозагрузке, и без него любой запрос ИИ падал бы с `os error 10061`
//! («конечный компьютер отверг запрос»). Сам поиск exe, TCP-проба и спаун живут в
//! lib (`vanguard_os_lib::core::ollama`), потому что тем же кодом пользуется
//! автостарт из `ai_core`: две копии уже разошлись списками кандидатов.
//! Здесь остаются только имена, которые зовёт окно.

use std::time::Duration;

/// Файл настроек. Пишется в ту же рабочую папку, что и заметки/скрипты,
/// то есть относительно CWD — как и всё остальное в проекте.
pub const SETTINGS_FILE: &str = "vanguard_settings.json";

/// Настройки, которые правятся в одноимённом окне.
///
/// Пустая строка у `model`/`reasoning_effort`/`keep_alive` на диске означает
/// «файла ещё не было» — [`AppSettings::load`] подставит туда значение из
/// окружения, чтобы окно показывало реальную конфигурацию, а не пустоту.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct AppSettings {
    /// Поднимать `ollama serve` при старте оболочки.
    #[serde(default)]
    pub ollama_autostart: bool,
    /// Тег модели Ollama, например `qwen3.5:9b`.
    #[serde(default)]
    pub model: String,
    /// `none` | `low` | `medium` | `high`. `none` — мышление выключено;
    /// пустое значение недопустимо, иначе гибридная модель уйдёт в раздумья
    /// на десятки секунд (см. замер в AGENTS.md).
    #[serde(default)]
    pub reasoning_effort: String,
    /// Сколько держать модель в VRAM: `-1` — не выгружать никогда.
    #[serde(default)]
    pub keep_alive: String,
}

impl AppSettings {
    /// Читает файл; отсутствие или битый JSON — не ошибка, а «настройки по умолчанию».
    pub fn load() -> Self {
        let mut s = std::fs::read_to_string(SETTINGS_FILE)
            .ok()
            .and_then(|text| serde_json::from_str::<AppSettings>(&text).ok())
            .unwrap_or_default();

        // Пустые поля добиваем из окружения: так окно показывает то, что реально
        // отправится в Ollama, а env остаётся источником правды до первого сохранения.
        if s.model.is_empty() {
            s.model = std::env::var("VANGUARD_AI_MODEL").unwrap_or_else(|_| String::from("qwen3.5:9b"));
        }
        if s.reasoning_effort.is_empty() {
            // Дефолт — пустая строка = полный thinking (27 с, «максимально умно»).
            // "none" выключает его (~1 с). См. замер-таблицу в ai_core.rs.
            s.reasoning_effort =
                std::env::var("VANGUARD_AI_REASONING_EFFORT").unwrap_or_default();
        }
        if s.keep_alive.is_empty() {
            s.keep_alive = std::env::var("VANGUARD_AI_KEEP_ALIVE").unwrap_or_else(|_| String::from("30m"));
        }
        s
    }

    /// Пишет файл. Ошибка возвращается наверх — в GUI-чат, не в консоль
    /// (в оболочке `println!` запрещён, прогресс виден только в чате).
    pub fn save(&self) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(SETTINGS_FILE, text).map_err(|e| format!("{} ({})", e, SETTINGS_FILE))
    }

    /// Кладёт настройки в окружение процесса — это и есть их применение.
    /// Вызывается и при старте, и при каждой правке в окне.
    ///
    /// Гонка с фоновым запросом теоретически возможна (окружение — глобальное),
    /// но `spawn_ai_request` читает env один раз, в первые микросекунды потока,
    /// до какой-либо сети — так что правка в окне либо успевает, либо нет, но
    /// полузаписанного значения модель не увидит.
    pub fn apply_to_env(&self) {
        std::env::set_var("VANGUARD_AI_MODEL", &self.model);
        std::env::set_var("VANGUARD_AI_REASONING_EFFORT", &self.reasoning_effort);
        std::env::set_var("VANGUARD_AI_KEEP_ALIVE", &self.keep_alive);
    }
}

/// Слушает ли кто-нибудь локальный порт Ollama.
///
/// **Разовый** вызов (старт приложения, кнопка в окне настроек) — не в кадре:
/// egui-цикл не место для сети, даже для loopback (так уже горел пробник бэкенда,
/// его поэтому вынесли в отдельный поток).
pub fn ollama_listening() -> bool {
    vanguard_os_lib::core::ollama::listening(
        "127.0.0.1",
        vanguard_os_lib::core::ollama::DEFAULT_PORT,
        Duration::from_millis(400),
    )
}

/// Запускает `ollama serve` фоном (см. [`vanguard_os_lib::core::ollama::spawn_serve`]).
pub fn spawn_ollama() -> Result<(), String> {
    vanguard_os_lib::core::ollama::spawn_serve()
}
