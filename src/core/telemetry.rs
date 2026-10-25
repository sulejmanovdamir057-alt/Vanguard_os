use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use sysinfo::{Disks, Networks, System};

/// Скорость одного сетевого интерфейса за последний тик daemon'а, байт/с.
/// Имя — то, что отдал sysinfo (дружественное имя интерфейса); GUI матчит его
/// с `Get-NetAdapter` по имени (регистронезависимо) и рисует «↓/↑» в строке
/// адаптера. Отдельный тип, а не пара полей в SystemMetrics: адаптеров может
/// быть сколько угодно, и список обновляется целиком каждый тик.
#[derive(Clone)]
pub struct NetRate {
    pub name: String,
    pub rx_bps: u64,
    pub tx_bps: u64,
}

#[derive(Clone)]
pub struct SystemMetrics {
    pub current_cpu_load: f32,
    pub current_ram_percent: f32,
    pub ram_info_text: String,
    pub disk_info_text: String,
    /// Байт/с по каждому интерфейсу (сеть). Список переписывается на каждом
    /// тике целиком — окно «Сеть» держит его снапшотом, а не гоняет опрос.
    pub net_rates: Vec<NetRate>,
    /// Номер тика daemon'а: GUI добавляет точку в график **один раз на тик**
    /// (сверяет с последним увиденным), а не на кадр — 60 FPS растянули бы
    /// хвост и исказили шкалу.
    pub tick: u64,
}

impl SystemMetrics {
    pub fn new() -> Self {
        Self::default()
    }
}

// clippy требует `Default` к любому `new()` без аргументов. Здесь дефолт — это не
// «пустая структура», а состояние «данные ещё не собраны», поэтому impl пишется
// руками: у derive получились бы пустые строки вместо подписей.
impl Default for SystemMetrics {
    fn default() -> Self {
        Self {
            current_cpu_load: 0.0,
            current_ram_percent: 0.0,
            ram_info_text: String::from("RAM: Gathering data..."),
            disk_info_text: String::from("DISK C: Gathering data..."),
            net_rates: Vec::new(),
            tick: 0,
        }
    }
}

pub fn spawn_telemetry_daemon(metrics_container: Arc<Mutex<SystemMetrics>>) {
    thread::spawn(move || {
        let mut sys = System::new_all();
        let mut disks = Disks::new_with_refreshed_list();
        // Сеть: sysinfo читает счётчики интерфейсов через IP Helper API —
        // без PowerShell и без отдельного процесса, поэтому тик сети стоит
        // микросекунды и не мешает рендеру. Первый refresh задаёт базлайн.
        let mut nets = Networks::new_with_refreshed_list();
        let mut prev: HashMap<String, (u64, u64)> = HashMap::new();
        let mut last_tick = Instant::now();
        loop {
            sys.refresh_cpu();
            sys.refresh_memory();
            disks.refresh_list();
            nets.refresh();
            let now = Instant::now();
            // Фактический интервал тика (sleep + работа); меньше 1 мс не бывает,
            // иначе деление на near-zero дало бы взрыв скорости.
            let dt = now.duration_since(last_tick).as_secs_f64().max(1e-3);
            last_tick = now;

            let cpu_load = sys.global_cpu_info().cpu_usage();

            let total_ram = sys.total_memory() as f64 / 1024.0 / 1024.0 / 1024.0;
            let used_ram = sys.used_memory() as f64 / 1024.0 / 1024.0 / 1024.0;
            let ram_percent = (used_ram / total_ram) * 100.0;

            let ram_text = format!("RAM USAGE: {:.1}GB / {:.1}GB ({:.1}%)", used_ram, total_ram, ram_percent);

            let mut disk_text = String::from("DISK C: NOT DETECTED");
            for disk in disks.list() {
                let mount_point = disk.mount_point().to_string_lossy();
                if mount_point.contains("C:") || mount_point == "/" {
                    let total_disk = disk.total_space() as f64 / 1024.0 / 1024.0 / 1024.0;
                    let free_disk = disk.available_space() as f64 / 1024.0 / 1024.0 / 1024.0;
                    disk_text = format!("DISK {}: {:.1}GB FREE / {:.1}GB TOTAL", if cfg!(target_os = "windows") { "C" } else { "ROOT" }, free_disk, total_disk);
                    break;
                }
            }

            // Сеть: total_* — кумулятивные счётчики с момента первого refresh;
            // байт/с = их дельта за интервал тика. Дельту берём сами от total_*,
            // а не полагаемся на семантику received() (в sysinfo 0.30 это «с
            // прошлого тика», но держаться на кумулятиве надёжнее при апгрейде).
            // Счётчик может «перепрыгнуть назад» (переподключение адаптера) —
            // saturating_sub даёт нулевую скорость, что честнее отрицательной.
            let mut net_rates: Vec<NetRate> = Vec::with_capacity(nets.list().len());
            for (name, data) in nets.list() {
                let rx = data.total_received();
                let tx = data.total_transmitted();
                let (prx, ptx) = prev.get(name).copied().unwrap_or((rx, tx));
                let rx_bps = rx.saturating_sub(prx) as f64 / dt;
                let tx_bps = tx.saturating_sub(ptx) as f64 / dt;
                prev.insert(name.clone(), (rx, tx));
                net_rates.push(NetRate {
                    name: name.clone(),
                    rx_bps: rx_bps as u64,
                    tx_bps: tx_bps as u64,
                });
            }
            // Сортировка — чтобы GUI видел стабильный порядок независимо от
            // того, в каком порядке интерфейсы вернула система.
            net_rates.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

            if let Ok(mut guard) = metrics_container.lock() {
                guard.current_cpu_load = cpu_load;
                guard.current_ram_percent = ram_percent as f32;
                guard.ram_info_text = ram_text;
                guard.disk_info_text = disk_text;
                guard.net_rates = net_rates;
                guard.tick += 1;
            }
            thread::sleep(Duration::from_millis(500));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Проба вживую: `cargo test --lib probe_nets -- --ignored --nocapture`.
    /// GUI матчит скорости с `Get-NetAdapter` по имени интерфейса — здесь
    /// видно, какие имена sysinfo реально отдаёт, не угадывая это по «в окне
    /// ничего не горит». Игнорируется по умолчанию: сеть у всех своя.
    #[test]
    #[ignore]
    fn probe_nets() {
        let mut nets = Networks::new_with_refreshed_list();
        thread::sleep(Duration::from_millis(700));
        nets.refresh();
        assert!(!nets.list().is_empty(), "sysinfo не увидел ни одного интерфейса");
        for (name, d) in nets.list() {
            println!("{}: rx={} tx={}", name, d.total_received(), d.total_transmitted());
        }
    }
}
