//! Протокол IPC ядра Vanguard: JSON-строки поверх TCP на локалхосте.
//!
//! # Почему JSON-строки поверх TCP
//! Ядро — отдельный процесс. Оболочка и ИИ-помощник шлют ему запросы и слушают
//! события. TCP на `127.0.0.1` выбран вместо named pipe потому, что его
//! отлаживается любым `telnet 127.0.0.1 7331`, а события (стриминг ИИ, логи
//! `/run`) едут вдоль того же открытого соединения — по одной JSON-строке на
//! событие, пока соединение живо. Ограничения на длину потока нет.
//!
//! # Формат
//! Каждая строка — один JSON-объект. Клиент шлёт [`Request`], ядро отвечает
//! потоком [`Response`]. События потока помечены
//! `kind = "event"` и имеют тот же `id`, что породивший их запрос — так клиент
//! не спутает параллельные потоки.

use serde::{Deserialize, Serialize};

/// Порт IPC-сервера ядра. Подобран так, чтобы не резервировался Windows'ом
/// (низкие (<1024) и типовые 8080/3000 стараемся не трогать).
pub const CORE_PORT: u16 = 7331;

/// Адрес ядра по умолчанию. Переопределяется переменной `VANGUARD_CORE_ADDR`
/// (например, для отладки ядра на другой машине — но IPC принципиально локальный).
pub const CORE_ADDR: &str = "127.0.0.1";

/// `FILE_ATTRIBUTE_*`, которые интересны окну «Файлы».
///
/// Биты отдаёт ядро (`GetFileAttributes` через `MetadataExt::file_attributes`),
/// а фильтрация — на стороне оболочки: ядро перечисляет **всё**, как «dir /a»,
/// и решение «показывать ли скрытые» живёт в настройке окна, а не в протоколе.
pub const FS_ATTR_HIDDEN: u32 = 0x2;
pub const FS_ATTR_SYSTEM: u32 = 0x4;

/// Типы дисков Win32 (`GetDriveTypeW`) — колонка «Тип» уровня «Этот компьютер».
pub const DRIVE_REMOVABLE: u32 = 2;
pub const DRIVE_FIXED: u32 = 3;
pub const DRIVE_REMOTE: u32 = 4;
pub const DRIVE_CDROM: u32 = 5;
pub const DRIVE_RAMDISK: u32 = 6;

/// Запись проводника: имя, директория ли это, размер в байтах и дата изменения.
///
/// Поля ниже `mtime` — расширение под «Проводник Windows» (атрибуты, данные
/// диска). Все они с `serde(default)`: `vanguard_core.exe` **переживает**
/// оболочку, и старое ядро, ещё не перезапущенное, обязано давать разбираемый
/// ответ — иначе ломался бы не одна колонка, а весь листинг.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FsEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Дата изменения, секунд от Unix-эпохи; `0` — данных нет. Своя колонка в
    /// списке, как в «Проводнике Windows».
    #[serde(default)]
    pub mtime: u64,
    /// Атрибуты Windows (`FILE_ATTRIBUTE_*`); `0` — данных нет. По ним окно
    /// прячет скрытые/системные записи (см. [`FsEntry::is_secret`]).
    #[serde(default)]
    pub attrs: u32,
    /// Метка тома диска («Мои данные»); пусто у обычных файлов и у диска без
    /// метки. Только на уровне «Этот компьютер».
    #[serde(default)]
    pub label: String,
    /// Тип диска по Win32 ([`DRIVE_FIXED`] и соседи); `0` — не диск.
    #[serde(default)]
    pub dtype: u32,
    /// Свободно / всего байт — только у дисков: колонка «Размер» на уровне
    /// «Этот компьютер» показывает свободное место, а полоса под именем —
    /// его долю.
    #[serde(default)]
    pub free: u64,
    #[serde(default)]
    pub total: u64,
    /// Файловая система тома (`NTFS`, `ReFS` …); пусто, если Win32 не ответил.
    #[serde(default)]
    pub fs_type: String,
}

impl FsEntry {
    /// Скрыта от глаз по умолчанию: атрибут HIDDEN **или** SYSTEM — так же,
    /// как «Проводник» прячет `desktop.ini` при выключенных «Скрытых элементах».
    pub fn is_secret(&self) -> bool {
        self.attrs & (FS_ATTR_HIDDEN | FS_ATTR_SYSTEM) != 0
    }

    /// Запись уровня «Этот компьютер», то есть диск.
    ///
    /// Определяется по **имени** (`C:\`), а не по `total`: даже если Win32-запросы
    /// статистики молча не прошли, диск остаётся диском и обязан рисоваться как
    /// диск. Обычный листинг такое имя дать не может — компонента каталога
    /// содержит слэш, а `:` в именах файлов Windows запрещён. Регистр буквы не
    /// важен: ядро отдаёт `C:\` в верхнем, но полагаться на это не стоит.
    pub fn is_drive(&self) -> bool {
        let b = self.name.as_bytes();
        b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
    }

    /// Вид диска для колонки «Тип» — по типу Win32, словами, как подписывает
    /// «Проводник». Для не-дисков колонку рисует оболочка ([`FsEntry::is_dir`]).
    pub fn drive_kind(&self) -> &'static str {
        match self.dtype {
            DRIVE_REMOVABLE => "Съёмный диск",
            DRIVE_FIXED => "Локальный диск",
            DRIVE_REMOTE => "Сетевой диск",
            DRIVE_CDROM => "Дисковод",
            DRIVE_RAMDISK => "Диск RAM",
            _ => "Диск",
        }
    }
}

/// Список одной директории. Возвращается в тексте [`Response::Ok`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsListing {
    /// Абсолютный путь перечисленного каталога (канонический, `\`), пусто —
    /// виртуальный уровень «Этот компьютер». Оболочка показывает его в
    /// хлебных крошках и сверяет обратно: ядро — источник истины о пути.
    pub path: String,
    /// Директории первыми, внутри — по алфавиту: так ядро гарантирует порядок
    /// **по умолчанию**. Окно «Файлы» может пересортировать список кликом по
    /// шапке колонки — это чисто UI-состояние (`FsExplorer::sort_col`), ответ
    /// ядра не переписывается и обратно не шлётся. На уровне «Этот компьютер»
    /// это диски.
    pub entries: Vec<FsEntry>,
}

/// Содержимое открытого файла. [`FsFile::path`] — абсолютный путь файла.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsFile {
    pub path: String,
    pub content: String,
}

/// Строка диспетчера устройств — поля `Get-PnPDevice` (ядро переименовывает
/// их в нижний регистр прямо в опросе). Имена и статусы не интерпретируем:
/// что вернул драйвер, то и показываем.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceEntry {
    /// FriendlyName; у части устройств пуст — окно покажет instance вместо него.
    #[serde(default)]
    pub name: String,
    /// Класс (Display, USB, System …) — заголовок группы, как дерево в Windows.
    #[serde(default)]
    pub class: String,
    /// OK / Unknown / Error — ровно то, что вернул PnP, без нормализации.
    #[serde(default)]
    pub status: String,
    /// InstanceId: идентификатор аппаратуры; при пустом name служит именем.
    #[serde(default)]
    pub instance: String,
    /// true — запись из виртуального драйвера (`drivers/`), а не реальный PnP.
    #[serde(default)]
    pub virtual_dev: bool,
}

/// Один виртуальный драйвер: это же его `drivers/<id>/driver.json` — ядро
/// читает манифест при опросе и перезаписывает его при переключении `enabled`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualDriver {
    pub id: String,
    pub name: String,
    /// Класс дерева, как у реальных устройств (MEDIA, System, DiskDrive …).
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub desc: String,
    /// Выключен ли. Хранится в манифесте: состояние переживает перезапуск ядра.
    #[serde(default = "driver_enabled_default")]
    pub enabled: bool,
}

/// Манифест без поля `enabled` — драйвер считается включённым.
fn driver_enabled_default() -> bool {
    true
}

/// Ответ на [`Request::HwDevices`] и [`Request::SetDriver`]: дерево устройств
/// (реальный PnP + включённые виртуальные) плюс полный перечень драйверов —
/// окну нужны обе половины, чтобы и дерево показать, и тумблеры отрисовать.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceView {
    pub devices: Vec<DeviceEntry>,
    pub drivers: Vec<VirtualDriver>,
}

/// Сетевой адаптер машины: поля `Get-NetAdapter` плюс сводка
/// `Get-NetIPConfiguration` (ядро сливает их по имени интерфейса). Имена и
/// статусы не интерпретируем — что вернула система, то и показываем.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetAdapter {
    #[serde(default)]
    pub name: String,
    /// Up / Disconnected / Disabled — статус Get-NetAdapter как есть.
    #[serde(default)]
    pub status: String,
    /// LinkSpeed: «1 Gbps», «100 Mbps» …
    #[serde(default)]
    pub speed: String,
    /// InterfaceDescription — имя оборудования/драйвера.
    #[serde(default)]
    pub desc: String,
    /// IPv4 через запятую (пусто, если адреса нет).
    #[serde(default)]
    pub ipv4: String,
    /// Шлюз по умолчанию (IPv4).
    #[serde(default)]
    pub gw: String,
    /// DNS-серверы IPv4 через запятую.
    #[serde(default)]
    pub dns: String,
}

/// Wi-Fi-сеть из `netsh wlan show networks`: SSID и сигнал.
/// Разбор locale-устойчив: ключ «SSID» не переводится ни в одной локали, а
/// сигнал узнаётся по значению с «%» (см. `bin/core.rs::parse_wifi`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetWifi {
    /// Пустой — скрытая сеть, GUI показывает это честно.
    pub ssid: String,
    /// 0..=100; 0 и означает «строки сигнала не было».
    #[serde(default)]
    pub signal: u8,
}

/// Ответ на [`Request::NetStatus`]: адаптеры с адресами плюс Wi-Fi-эфир.
/// `wifi_hw` — есть ли Wi-Fi-аппаратура вообще: без него пустой список
/// ничего не значит (нет интерфейса или эфир пуст — разные состояния).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetView {
    pub adapters: Vec<NetAdapter>,
    pub wifi: Vec<NetWifi>,
    #[serde(default)]
    pub wifi_hw: bool,
}

/// Запрос к ядру. Одна строка JSON на соединение.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    /// Слеш-команда шелла (`/apps`, `/hardware`, `/wipe`, `/help`, `/reset`).
    /// `/run` тоже принимается, но для потока логов удобнее [`Request::RunScript`].
    Shell { query: String },
    /// Запустить скрипт `<id>` фоном; логи придут потоком [`Event::TaskLog`].
    RunScript { id: String },
    /// Скомпилировать Rust-код, который прислал ИИ (тяжёлая операция — едет
    /// в ядро, чтобы не замораживать рендер оболочки). Ответ — одним
    /// [`Response::Output`] со строкой результата, как в `execute_ai_action`.
    CompileRust {
        code: String,
        description: String,
        gen_id: u32,
    },
    // ── C#-приложения ──
    /// Скомпилировать C#-вход приложения (`main.cs` через csc / `app.csproj`
    /// через `dotnet build`) и запустить отдельным процессом. Тяжело (секунды)
    /// — едет в ядро, как `CompileRust`; клиент держит `bg_tasks`. Ответ — PID
    /// строкой, ошибка — хвост вывода компилятора. `dir` — папка приложения
    /// (`apps/<id>`, относительно общего CWD), `entry` — голый файл из манифеста.
    RunCsApp { dir: String, entry: String },
    /// Go-вход приложения (`.go`): сборка `go build` в ядре и запуск
    /// отдельным процессом — та же кухня, что `RunCsApp` (секунды → ядро,
    /// клиент держит `bg_tasks`). Ответ — PID строкой, ошибка — хвост вывода
    /// сборщика. `dir`/`entry` — те же правила, что у C#.
    RunGoApp { dir: String, entry: String },
    /// Java-вход приложения (`.java` → компиляция javac в ядре, `.jar` → `java -jar`
    /// сразу): та же кухня, что `RunGoApp` (секунды, `bg_tasks`). Ответ — PID
    /// строкой, ошибка — хвост вывода javac. `dir`/`entry` — те же правила, что
    /// у C#/Go; нужен JDK, не JRE.
    RunJavaApp { dir: String, entry: String },
    /// Сохранить Python-код, присланный ИИ, в `vanguard_gen_<id>.py`.
    SaveScript {
        code: String,
        description: String,
        gen_id: u32,
    },
    /// Прочитать исходник скрипта (для проводника скриптов).
    ReadScript { id: String },
    /// Список сгенерированных скриптов (id, имя, размер) — для окон Лаунчера/Проводника.
    ListScripts,
    /// Счётчик реплик в журнале диалогов (окно Neural Trainer).
    DialogueCount,
    // ── Диспетчер устройств ──
    /// Реальная аппаратура машины, **только чтение** (`Get-PnPDevice` в ядре).
    /// Ответ — [`DeviceView`]; опрос дорог (~1 с на холодный PowerShell),
    /// поэтому клиент шлёт его по кнопке «Обновить», а не каждый кадр.
    HwDevices,
    /// Включить/выключить виртуальный драйвер — переписывает `enabled` в его
    /// `drivers/<id>/driver.json`. Ответ — свежий [`DeviceView`]: клиенту
    /// второй запрос не нужен, а сам опрос PnP берётся из кэша (аппаратура
    /// от переключения не меняется).
    SetDriver { id: String, enabled: bool },
    // ── Сеть ──
    /// Адаптеры с IP/шлюзом/DNS плюс Wi-Fi-эфир — **только чтение**
    /// (`Get-NetAdapter` + `Get-NetIPConfiguration` + netsh в ядре). Ответ —
    /// [`NetView`]; опрос дорог (PowerShell — секунды на холодную), поэтому
    /// клиент шлёт его при первом открытии окна «Сеть» и по кнопке
    /// «Обновить», а не каждый кадр.
    NetStatus,
    /// Включение/отключение сетевого адаптера. Командлеты требуют повышенных
    /// прав — ядро шлёт команду через runas-мост (`vlaunch runas powershell`),
    /// UAC подтверждает пользователь (авто-подтверждения нет). Ответ моста —
    /// только «запрос отправлен»: итог проверяется свежим [`Request::NetStatus`].
    SetAdapter { name: String, enable: bool },
    // ── Запуски средствами Windows (C#-мост `tools/vlaunch.cs`) ──
    /// ShellExecute через хелпер `vlaunch`: `runas` — с повышением (придётся
    /// подтвердить UAC, ответ запроса ждёт — клиент держит `bg_tasks`),
    /// `aumid`/`clsid` — системные приложения Windows, `shell` — обычный запуск.
    /// `mode` — белый список строк; ответ — строка хелпера (`pid=…`).
    ShellExec { mode: String, target: String },
    // ── Проводник «Файлы» ──
    // Все пути **абсолютные** (`C:\Users\...`); пустая строка в FsList —
    // виртуальный уровень «Этот компьютер», где ядро отдаёт диски. Песочницы
    // больше нет: проводник видит все диски машины, как настоящий «Проводник
    // Windows» (решение 2026-10-18). Убрана она была не ради безопасности
    // ядра, а чтобы не показывать папку проекта вместо компьютера; контроль
    // остался один — `bin/core.rs::resolve_path` не пропускает `..` и
    // относительные пути, иначе два клиента с разным CWD увидели бы разное.

    /// Список директории. Ответ — JSON [`FsListing`]; пустой `path` — диски.
    FsList { path: String },
    /// Содержимое UTF-8 файла. Ответ — JSON [`FsFile`].
    FsRead { path: String },
    /// Записать файл: создаёт или перезаписывает целиком (путь SAVE открытого файла).
    FsWrite { path: String, content: String },
    /// Создать пустой файл. Существующий **не** перезаписывает — иначе кнопка
    /// «＋ Файл» обнуляла бы файл с уже занятым именем.
    FsCreate { path: String },
    /// Создать директорию вместе со всеми родителями.
    FsMkdir { path: String },
    /// Переименовать или переместить файл/директорию (оба пути абсолютные).
    FsRename { from: String, to: String },
    /// Скопировать файл или дерево каталогов: `src` → полный путь `dst`.
    /// Существующую цель **не** перезаписывает (то же правило, что у
    /// `FsCreate`/`FsRename`), корень диска копировать нельзя, и дерево нельзя
    /// скопировать внутрь самого себя — иначе рекурсия ушла бы в себя.
    /// **Новый вариант для старого ядра**: неизвестный `cmd` ядро отвечает
    /// `битый запрос` — грейсфул, без падения соединения (в отличие от новых
    /// *полей*, которым нужен `#[serde(default)]`).
    FsCopy { src: String, dst: String },
    /// Удалить файл, пустую директорию или дерево целиком.
    FsDelete { path: String },
    /// Пустой heartbeat: ядро живо, если отвечает `{"kind":"ok"}`.
    Ping,
}

/// Ответ ядра. Первые три строки — результат запроса, остальные — события потока.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    /// Конечный результат запроса: текст, вывод команды, результат компиляции.
    Ok {
        /// Тот же `id`, если клиент его передал (для сопоставления запросов).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        text: String,
    },
    /// Ядру не удалось выполнить запрос (файл не найден, `rustc` не запустился…).
    Err {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        text: String,
    },
    /// Событие живого потока: строка лога фоновой задачи.
    Event {
        id: u64,
        #[serde(flatten)]
        event: Event,
    },
    /// Heartbeat на [`Request::Ping`].
    Pong,
}

/// События потока. Живут внутри [`Response::Event`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Очередная строка вывода фоновой задачи (`/run`).
    TaskLog { line: String },
}

impl Response {
    /// Удобный конструктор успешного ответа без id.
    pub fn ok(text: impl Into<String>) -> Self {
        Response::Ok { id: None, text: text.into() }
    }

    /// Ответ с явным id (для сопоставления с запросом клиента).
    pub fn ok_id(id: u64, text: impl Into<String>) -> Self {
        Response::Ok { id: Some(id), text: text.into() }
    }

    /// Удобный конструктор ошибки без id.
    pub fn err(text: impl Into<String>) -> Self {
        Response::Err { id: None, text: text.into() }
    }
}

/// Код порта по умолчанию нужен и ядру (слушать), и клиентам (подключаться).
/// Симметрия гарантируется общим [`CORE_PORT`] — здесь просто экспорт для
/// краткости в `core::main`.
pub fn core_addr() -> String {
    format!("{}:{}", CORE_ADDR, CORE_PORT)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Провод от **старого** ядра: поле `mtime` уже есть, новых нет. Ответ
    /// обязан разбираться, а новые поля — получить значения по умолчанию.
    /// Тот же сценарий, что однажды сломался с `mtime`, — поэтому он и
    /// зафиксирован тестом, а не только док-строкой.
    #[test]
    fn fs_entry_parses_wire_without_new_fields() {
        let old = r#"{"name":"a.txt","is_dir":false,"size":7,"mtime":1700000000}"#;
        let e: FsEntry = serde_json::from_str(old).expect("старый провод обязан разбираться");
        assert_eq!(e.name, "a.txt");
        assert_eq!(e.size, 7);
        assert_eq!(e.mtime, 1700000000);
        assert_eq!(e.attrs, 0);
        assert_eq!(e.dtype, 0);
        assert_eq!(e.free, 0);
        assert_eq!(e.total, 0);
        assert!(e.label.is_empty());
        assert!(e.fs_type.is_empty());
    }

    /// Новые поля обязаны и уходить в JSON (иначе оболочка новая + ядро новое
    /// всё равно получало бы дефолты и фильтр «скрытые» молча ничего не фильтровал).
    #[test]
    fn fs_entry_round_trips_new_fields() {
        let e = FsEntry {
            name: String::from("desktop.ini"),
            attrs: FS_ATTR_HIDDEN | FS_ATTR_SYSTEM,
            ..FsEntry::default()
        };
        let json = serde_json::to_string(&e).expect("serialize");
        let back: FsEntry = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.attrs, FS_ATTR_HIDDEN | FS_ATTR_SYSTEM);
        assert!(back.is_secret());
    }

    #[test]
    fn secret_and_drive_detection() {
        let mut e = FsEntry { attrs: FS_ATTR_SYSTEM, ..FsEntry::default() };
        assert!(e.is_secret());
        e.attrs = FS_ATTR_HIDDEN;
        assert!(e.is_secret());
        e.attrs = 0;
        assert!(!e.is_secret());

        let d = FsEntry { name: String::from("C:\\"), ..FsEntry::default() };
        assert!(d.is_drive());
        let lower = FsEntry { name: String::from("z:\\"), ..FsEntry::default() };
        assert!(lower.is_drive());
        let f = FsEntry { name: String::from("c.txt"), ..FsEntry::default() };
        assert!(!f.is_drive());
        let dir = FsEntry { name: String::from("Windows"), ..FsEntry::default() };
        assert!(!dir.is_drive());
    }

    #[test]
    fn drive_kind_names_the_win32_types() {
        let mk = |dtype| FsEntry { dtype, ..FsEntry::default() };
        assert_eq!(mk(DRIVE_FIXED).drive_kind(), "Локальный диск");
        assert_eq!(mk(DRIVE_REMOVABLE).drive_kind(), "Съёмный диск");
        assert_eq!(mk(DRIVE_REMOTE).drive_kind(), "Сетевой диск");
        assert_eq!(mk(0).drive_kind(), "Диск");
    }
}
