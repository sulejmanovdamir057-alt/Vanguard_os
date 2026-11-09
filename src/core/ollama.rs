//! Локальный демон Ollama: где лежит `ollama.exe`, слушает ли порт, как поднять.
//!
//! Один источник правды, потому что потребителей два и они в разных местах:
//! `ai_core::ensure_local_backend` поднимает демон сам, когда запрос не смог даже
//! соединиться (иначе после перезагрузки машины чат «мёртв» до тех пор, пока
//! человек не вспомнит про `ollama serve`), а окно «Настройки» делает то же самое
//! по галочке при старте. Две копии этого поиска уже начали расходиться — в одной
//! был PATH, в другой `ProgramFiles`, — поэтому путь и спаун живут здесь.
//!
//! Модуль намеренно **без egui и без сети кроме TCP-пробы**: он вызывается из
//! фонового потока запроса, где кадр держать нельзя.

use std::path::PathBuf;
use std::time::Duration;

/// Порт, на котором `ollama serve` слушает по умолчанию.
pub const DEFAULT_PORT: u16 = 11434;

/// Где искать `ollama.exe`. Порядок: явный override, затем обычные места установки,
/// затем PATH.
///
/// `VANGUARD_OLLAMA_EXE` — и для нестандартной установки, и для тестов: читать одну
/// переменную дешевле, чем обходить диск.
pub fn exe_path() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("VANGUARD_OLLAMA_EXE") {
        candidates.push(PathBuf::from(p));
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local)
                .join("Programs")
                .join("Ollama")
                .join("ollama.exe"),
        );
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(pf) = std::env::var(var) {
            candidates.push(PathBuf::from(pf).join("Ollama").join("ollama.exe"));
        }
    }
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    // Последний шанс: PATH (сюда попадает установка «вручную»).
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join("ollama.exe"))
        .find(|p| p.is_file())
}

/// Отвечает ли кто-нибудь на `host:port` прямо сейчас.
///
/// Имя резолвится (`localhost` → 127.0.0.1/::1) и адреса пробуются по очереди:
/// на этой машине демон слушает только IPv4, а `localhost` отдаёт сначала IPv6 —
/// без перебора по списку проба врала бы «не отвечает» на живом демоне.
pub fn listening(host: &str, port: u16, timeout: Duration) -> bool {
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

/// Поднимает `ollama serve` фоном: без окна консоли, stdio в никуда.
///
/// Путь к `ollama.exe` здесь содержит кириллицу, но `Command` на Windows идёт через
/// `CreateProcessW`, поэтому 8.3-трюк (он нужен PowerShell'ному `Start-Process`,
/// который ломается на не-ASCII путях) не требуется.
///
/// Если демон уже жив, спаун всё равно вернёт `Ok`, а дочерний процесс упадёт на
/// захвате порта — сверять надо [`listening`], а не результат спауна.
pub fn spawn_serve() -> Result<(), String> {
    let exe = exe_path().ok_or_else(|| {
        String::from("ollama.exe не найден: ни в %LOCALAPPDATA%\\Programs\\Ollama, ни в Program Files, ни в PATH")
    })?;

    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("serve")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // create_no_window: служебный демон, отдельное консольное окно не нужно —
    // оно бы мигнуло поверх того, что делает пользователь.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    match cmd.spawn() {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("{}: {}", exe.display(), e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Проба обязана быть честной в обе стороны: живой сокет — `true`, закрытый
    /// порт — `false`. Иначе автостарт либо не срабатывал бы никогда, либо поднимал
    /// демон поверх работающего.
    #[test]
    fn listening_reports_both_states() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("свободный порт");
        let port = listener.local_addr().unwrap().port();
        assert!(listening("127.0.0.1", port, Duration::from_millis(300)));

        // Освободили порт — проба обязана это увидеть.
        drop(listener);
        assert!(!listening("127.0.0.1", port, Duration::from_millis(200)));

        // Несуществующее имя — не паника, а честное «нет».
        assert!(!listening("no-such-host.invalid", 1, Duration::from_millis(200)));
    }

    /// Override читается раньше стандартных мест — иначе тесты и нестандартная
    /// установка не смогли бы указать свой бинарь.
    #[test]
    fn exe_path_prefers_env_override() {
        let dir = std::env::temp_dir().join("vanguard_ollama_override_test");
        std::fs::create_dir_all(&dir).expect("временный каталог");
        let fake = dir.join("ollama.exe");
        std::fs::write(&fake, b"not really an exe").expect("файл-заглушка");

        let old = std::env::var("VANGUARD_OLLAMA_EXE").ok();
        std::env::set_var("VANGUARD_OLLAMA_EXE", &fake);
        let found = exe_path();
        match old {
            Some(v) => std::env::set_var("VANGUARD_OLLAMA_EXE", v),
            None => std::env::remove_var("VANGUARD_OLLAMA_EXE"),
        }
        let _ = std::fs::remove_file(&fake);
        let _ = std::fs::remove_dir(&dir);

        assert_eq!(found.as_deref(), Some(fake.as_path()));
    }
}
