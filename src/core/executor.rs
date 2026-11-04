use std::path::Path;
use std::process::Command;

pub struct VanguardExecutor;

impl VanguardExecutor {
    /// Лог исполнения (то, что уходит в чат/терминал). Признак успеха отбрасывается —
    /// этим путём идут `/run`, ядро и ручной запуск, которым нужен только вывод.
    pub fn execute_script(file_id: &str) -> String {
        Self::execute_script_checked(file_id).1
    }

    /// То же, что [`Self::execute_script`], но возвращает **и признак успеха**:
    /// авто-запуску нужно знать, упал ли скрипт, чтобы запустить авто-почин
    /// (см. `AiEvent::Executed { failed }` и `repair_pending` в app.rs).
    /// `false` = ненулевой выходной код (трейсбек в логе) либо python не найден.
    pub fn execute_script_checked(file_id: &str) -> (bool, String) {
        let target_file = format!("vanguard_gen_{}.py", file_id);

        if !Path::new(&target_file).exists() {
            return (false, format!(">> ERROR: File [ {} ] not found on disk.", target_file));
        }

        let py_cmd = if cfg!(target_os = "windows") { "python" } else { "python3" };
        match Command::new(py_cmd).arg(&target_file).output() {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);

                if output.status.success() {
                    (true, format!(">> EXECUTING {}...\n{}\n{}\n{}\n>> PROCESS TERMINATED WITH EXIT CODE 0.", target_file, "-".repeat(40), stdout, "-".repeat(40)))
                } else {
                    (false, format!(">> PROCESS CRASHED:\n{}\n{}\n{}\n>> EXIT CODE {}.", "-".repeat(40), stderr, "-".repeat(40), output.status.code().unwrap_or(1)))
                }
            }
            Err(err) => (false, format!(">> EXECUTION SYSTEM CRASH: {}", err)),
        }
    }
}