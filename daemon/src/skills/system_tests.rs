//! Pruebas de la habilidad de estado del sistema, con una fuente de `/proc` y
//! `/sys` de mentira: nada lee la máquina real. El reloj de Tokio va pausado
//! (`start_paused`), así que la ventana de 300 ms del %CPU no se espera de verdad.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;

use super::*;

/// El uid del propio demonio en las pruebas.
const OWN_UID: u32 = 1000;

// ── La fuente de mentira ────────────────────────────────────────────────────────

/// Una fuente que devuelve, en cada método de muestreo (`read_stat`,
/// `read_pid_stat`), la muestra de la llamada número N (la última si se pasan), y
/// anota qué se le pidió.
struct FakeSource {
    stats: Vec<Option<String>>,
    stat_calls: AtomicUsize,
    meminfo: Option<String>,
    loadavg: Option<String>,
    pids: Vec<u32>,
    pid_stats: HashMap<u32, Vec<Option<String>>>,
    pid_stat_calls: Mutex<HashMap<u32, usize>>,
    list_pids_calls: AtomicUsize,
    comms: HashMap<u32, String>,
    cmdlines: HashMap<u32, Vec<String>>,
    uids: HashMap<u32, Option<u32>>,
    events: Mutex<Vec<String>>,
    uid_checked: Mutex<Vec<u32>>,
    cmdline_reads: Mutex<Vec<u32>>,
    comm_reads: Mutex<Vec<u32>>,
    power: Vec<(String, HashMap<String, String>)>,
    power_attrs_asked: Mutex<HashSet<String>>,
    nets: Vec<String>,
    net_stats: HashMap<(String, String), String>,
    net_stats_asked: Mutex<HashSet<String>>,
}

impl FakeSource {
    /// Una máquina sana de 2 núcleos, sin procesos, sin batería ni red. Las dos
    /// muestras de `/proc/stat` dan un delta de total 400 y de ocioso 300 (25 % de
    /// uso). Memoria: 1 000 000 kB con 250 000 disponibles (75 % usada) y swap de
    /// 200 000 kB con 150 000 libres (25 %).
    fn healthy() -> Self {
        Self {
            stats: vec![
                Some(stat_text(&[100, 0, 100, 700, 100, 0, 0, 0], 2)),
                Some(stat_text(&[150, 0, 150, 900, 200, 0, 0, 0], 2)),
            ],
            stat_calls: AtomicUsize::new(0),
            meminfo: Some(
                "MemTotal:        1000000 kB\nMemFree:          100000 kB\n\
                 MemAvailable:     250000 kB\nSwapTotal:        200000 kB\n\
                 SwapFree:         150000 kB\n"
                    .to_owned(),
            ),
            loadavg: Some("0.52 0.41 0.30 1/234 5678\n".to_owned()),
            pids: Vec::new(),
            pid_stats: HashMap::new(),
            pid_stat_calls: Mutex::default(),
            list_pids_calls: AtomicUsize::new(0),
            comms: HashMap::new(),
            cmdlines: HashMap::new(),
            uids: HashMap::new(),
            events: Mutex::default(),
            uid_checked: Mutex::default(),
            cmdline_reads: Mutex::default(),
            comm_reads: Mutex::default(),
            power: Vec::new(),
            power_attrs_asked: Mutex::default(),
            nets: Vec::new(),
            net_stats: HashMap::new(),
            net_stats_asked: Mutex::default(),
        }
    }

    /// Un proceso con sus dos muestras de jiffies (utime) y su rss en páginas.
    fn with_proc(
        mut self,
        pid: u32,
        comm: &str,
        cmdline: &str,
        jiffies: (u64, u64),
        rss_pages: u64,
    ) -> Self {
        self.pids.push(pid);
        self.pid_stats.insert(
            pid,
            vec![
                Some(pid_stat_text(pid, comm, jiffies.0, 0, rss_pages)),
                Some(pid_stat_text(pid, comm, jiffies.1, 0, rss_pages)),
            ],
        );
        self.comms.insert(pid, format!("{comm}\n"));
        self.cmdlines
            .insert(pid, cmdline.split_whitespace().map(str::to_owned).collect());
        self
    }

    /// Un proceso cuya línea de comandos se da ya partida en argumentos (para los
    /// que traen espacios adentro).
    fn with_argv(self, pid: u32, comm: &str, argv: &[&str], jiffies: (u64, u64), rss: u64) -> Self {
        let mut source = self.with_proc(pid, comm, "", jiffies, rss);
        source
            .cmdlines
            .insert(pid, argv.iter().map(|a| (*a).to_owned()).collect());
        source
    }

    /// El dueño de un pid (por omisión, el propio uid). `None`: no se pudo saber.
    fn with_owner(mut self, pid: u32, uid: Option<u32>) -> Self {
        self.uids.insert(pid, uid);
        self
    }

    /// Reemplaza las muestras de `read_pid_stat` de un pid.
    fn with_pid_samples(mut self, pid: u32, samples: Vec<Option<String>>) -> Self {
        self.pid_stats.insert(pid, samples);
        self
    }

    fn with_battery(mut self, name: &str, attrs: &[(&str, &str)]) -> Self {
        self.power.push((
            name.to_owned(),
            attrs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        ));
        self
    }

    fn with_net(mut self, name: &str, operstate: &str, rx: u64, tx: u64) -> Self {
        self.nets.push(name.to_owned());
        for (stat, value) in [
            ("operstate", operstate.to_owned()),
            ("rx_bytes", rx.to_string()),
            ("tx_bytes", tx.to_string()),
        ] {
            self.net_stats.insert((name.to_owned(), stat.into()), value);
        }
        self
    }

    fn pid_stat_total(&self) -> usize {
        self.pid_stat_calls.lock().values().sum()
    }
}

fn nth<T: Clone>(samples: &[Option<T>], call: usize) -> Option<T> {
    samples
        .get(call.min(samples.len().saturating_sub(1)))
        .cloned()
        .flatten()
}

impl SystemSource for FakeSource {
    fn read_stat(&self) -> Option<String> {
        self.events.lock().push("stat".into());
        let call = self.stat_calls.fetch_add(1, Ordering::SeqCst);
        nth(&self.stats, call)
    }

    fn read_meminfo(&self) -> Option<String> {
        self.events.lock().push("meminfo".into());
        self.meminfo.clone()
    }

    fn read_loadavg(&self) -> Option<String> {
        self.events.lock().push("loadavg".into());
        self.loadavg.clone()
    }

    fn list_pids(&self) -> Vec<u32> {
        self.list_pids_calls.fetch_add(1, Ordering::SeqCst);
        self.pids.clone()
    }

    fn own_uid(&self) -> u32 {
        OWN_UID
    }

    fn pid_uid(&self, pid: u32) -> Option<u32> {
        self.uid_checked.lock().push(pid);
        self.uids.get(&pid).copied().unwrap_or(Some(OWN_UID))
    }

    fn read_pid_stat(&self, pid: u32) -> Option<String> {
        self.events.lock().push(format!("pid:{pid}"));
        let call = {
            let mut calls = self.pid_stat_calls.lock();
            let entry = calls.entry(pid).or_insert(0);
            let current = *entry;
            *entry += 1;
            current
        };
        nth(self.pid_stats.get(&pid)?, call)
    }

    fn read_pid_comm(&self, pid: u32) -> Option<String> {
        self.comm_reads.lock().push(pid);
        self.comms.get(&pid).cloned()
    }

    fn read_pid_cmdline(&self, pid: u32) -> Option<Vec<String>> {
        self.cmdline_reads.lock().push(pid);
        self.cmdlines.get(&pid).cloned()
    }

    fn list_power_supply(&self) -> Vec<String> {
        self.events.lock().push("power".into());
        self.power.iter().map(|(name, _)| name.clone()).collect()
    }

    fn read_power_supply_attr(&self, name: &str, attr: &str) -> Option<String> {
        self.power_attrs_asked.lock().insert(attr.to_owned());
        self.power
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, attrs)| attrs.get(attr).cloned())
    }

    fn list_net_ifaces(&self) -> Vec<String> {
        self.events.lock().push("net".into());
        self.nets.clone()
    }

    fn read_net_stat(&self, iface: &str, stat: &str) -> Option<String> {
        self.net_stats_asked.lock().insert(stat.to_owned());
        self.net_stats
            .get(&(iface.to_owned(), stat.to_owned()))
            .cloned()
    }
}

/// Un `/proc/stat` con la línea agregada y `cores` líneas `cpuN`.
fn stat_text(fields: &[u64; 8], cores: usize) -> String {
    let joined = fields
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let mut text = format!("cpu  {joined} 0 0\n");
    for core in 0..cores {
        text.push_str(&format!("cpu{core} {joined} 0 0\n"));
    }
    text.push_str("intr 12345\nctxt 999\n");
    text
}

/// Un `/proc/<pid>/stat` bien formado: estado (campo 3), diez ceros (4 a 13),
/// `utime` (14), `stime` (15), ocho ceros (16 a 23) y el rss (24).
fn pid_stat_text(pid: u32, comm: &str, utime: u64, stime: u64, rss: u64) -> String {
    pid_stat_with_start(pid, comm, utime, stime, rss, 1000)
}

/// Lo mismo, con el `starttime` (campo 22) a elección: seis ceros (16 a 21), el
/// `starttime`, un cero (23) y el rss (24).
fn pid_stat_with_start(
    pid: u32,
    comm: &str,
    utime: u64,
    stime: u64,
    rss: u64,
    starttime: u64,
) -> String {
    format!(
        "{pid} ({comm}) S 1 0 0 0 0 0 0 0 0 0 {utime} {stime} 0 0 0 0 0 0 {starttime} 0 {rss} 99 0 0\n"
    )
}

// ── Armado de la habilidad y de las llamadas ────────────────────────────────────

fn skill(source: &Arc<FakeSource>) -> SystemStatusSkill {
    SystemStatusSkill::new(source.clone())
}

fn ctx() -> SkillCtx {
    SkillCtx {
        conversation_id: "c1".into(),
    }
}

async fn run(skill: &SystemStatusSkill, args: Value) -> Result<ToolOutcome, Error> {
    skill.call("read_system_status", &args, &ctx()).await
}

fn raw_text(outcome: Result<ToolOutcome, Error>) -> String {
    match outcome.expect("tenía que dar resultado") {
        ToolOutcome::Result(text) => text,
        _ => panic!("se esperaba un resultado"),
    }
}

fn result_json(outcome: Result<ToolOutcome, Error>) -> Value {
    serde_json::from_str(&raw_text(outcome)).unwrap()
}

fn assert_invalid(outcome: Result<ToolOutcome, Error>) {
    match outcome {
        Err(Error::InvalidArgs(_)) => {}
        Err(other) => panic!("se esperaba InvalidArgs, vino {other:?}"),
        Ok(_) => panic!("se esperaba InvalidArgs"),
    }
}

/// Una línea de comandos partida en argumentos por los espacios.
fn argv(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

fn pids_of(result: &Value) -> Vec<u64> {
    result["processes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["pid"].as_u64().unwrap())
        .collect()
}

// ── Parseos puros ───────────────────────────────────────────────────────────────

#[test]
fn parse_pid_stat_lee_los_campos_de_un_comm_comun() {
    let stat = parse_pid_stat(&pid_stat_text(42, "bash", 7, 5, 321)).unwrap();
    assert_eq!(
        stat,
        PidStat {
            jiffies: 12,
            rss_pages: 321,
            starttime: 1000,
        }
    );
}

#[test]
fn parse_pid_stat_sobrevive_a_un_comm_con_espacios_y_parentesis() {
    // El comm puede traer espacios y paréntesis: se parsea desde el último `)`.
    for comm in ["my proc", "(weird)", "a) S 9 9 (b", "x (y) z"] {
        let stat = parse_pid_stat(&pid_stat_text(7, comm, 30, 4, 55))
            .unwrap_or_else(|| panic!("no parseó el comm «{comm}»"));
        assert_eq!(stat.jiffies, 34, "comm «{comm}»");
        assert_eq!(stat.rss_pages, 55, "comm «{comm}»");
    }
}

#[test]
fn parse_pid_stat_rechaza_lo_que_no_tiene_forma_de_stat() {
    assert_eq!(parse_pid_stat(""), None);
    assert_eq!(parse_pid_stat("42 bash S 1 2 3"), None, "sin paréntesis");
    assert_eq!(parse_pid_stat("42 (bash) S 1 2 3"), None, "sin los tiempos");
    assert_eq!(
        parse_pid_stat("42 (bash) S 1 0 0 0 0 0 0 0 0 0 xx yy"),
        None,
        "tiempos que no son números"
    );
}

#[test]
fn comm_from_stat_devuelve_el_nombre_entero_aunque_traiga_parentesis() {
    assert_eq!(
        comm_from_stat(&pid_stat_text(1, "my proc", 0, 0, 0)).as_deref(),
        Some("my proc")
    );
    assert_eq!(
        comm_from_stat(&pid_stat_text(1, "(weird)", 0, 0, 0)).as_deref(),
        Some("(weird)")
    );
    assert_eq!(comm_from_stat("sin parentesis"), None);
}

#[test]
fn parse_cpu_times_suma_ocho_campos_sin_guest_y_cuenta_iowait_como_ocioso() {
    // user nice system idle iowait irq softirq steal guest guest_nice
    let times =
        parse_cpu_times("cpu  1 2 3 4 5 6 7 8 1000 2000\ncpu0 9 9 9 9 9 9 9 9 9 9\n").unwrap();
    assert_eq!(times.total, 1 + 2 + 3 + 4 + 5 + 6 + 7 + 8);
    assert_eq!(times.idle, 4 + 5);
}

#[test]
fn parse_cpu_times_ignora_las_lineas_por_nucleo_y_rechaza_lo_incompleto() {
    assert_eq!(parse_cpu_times("cpu0 1 2 3 4 5 6 7 8\n"), None);
    assert_eq!(parse_cpu_times("cpu 1 2 3\n"), None, "menos de 4 campos");
    assert_eq!(parse_cpu_times(""), None);
    // Con sólo cuatro campos (kernels viejos) el iowait cuenta como cero.
    assert_eq!(
        parse_cpu_times("cpu 10 0 10 80\n"),
        Some(CpuTimes {
            total: 100,
            idle: 80
        })
    );
}

#[test]
fn parse_cpu_count_cuenta_las_lineas_por_nucleo_y_nunca_baja_de_uno() {
    assert_eq!(parse_cpu_count(&stat_text(&[1; 8], 4)), 4);
    assert_eq!(parse_cpu_count("cpu 1 2 3 4\nintr 5\n"), 1);
    assert_eq!(parse_cpu_count(""), 1);
}

#[test]
fn parse_meminfo_toma_cada_clave_y_deja_en_cero_lo_que_falta() {
    let info = parse_meminfo(
        "MemTotal:       16000000 kB\nMemFree: 1 kB\nMemAvailable:    4000000 kB\n\
         SwapTotal:       2000000 kB\nSwapFree:        1500000 kB\n",
    );
    assert_eq!(
        info,
        MemInfo {
            mem_total_kb: 16_000_000,
            mem_available_kb: 4_000_000,
            swap_total_kb: 2_000_000,
            swap_free_kb: 1_500_000,
        }
    );
    assert_eq!(parse_meminfo("basura"), MemInfo::default());
}

#[test]
fn parse_loadavg_lee_las_tres_cargas_y_rechaza_lo_incompleto() {
    assert_eq!(
        parse_loadavg("0.52 0.41 0.30 1/234 5678\n"),
        Some((0.52, 0.41, 0.30))
    );
    assert_eq!(parse_loadavg("0.52 0.41"), None);
    assert_eq!(parse_loadavg("a b c"), None);
    assert_eq!(parse_loadavg(""), None);
}

#[test]
fn global_cpu_percent_es_uno_menos_ocioso_sobre_total() {
    assert_eq!(global_cpu_percent(300, 400), 25.0);
    assert_eq!(global_cpu_percent(0, 400), 100.0);
    assert_eq!(global_cpu_percent(400, 400), 0.0);
    // Dos muestras iguales: sin división por cero.
    assert_eq!(global_cpu_percent(0, 0), 0.0);
    // Un ocioso mayor que el total (muestras raras) no da negativo.
    assert_eq!(global_cpu_percent(500, 400), 0.0);
}

#[test]
fn process_cpu_percent_se_normaliza_al_total_de_nucleos() {
    // 20 de 400 jiffies en un sistema de 2 núcleos: 20/400*2*100.
    assert_eq!(process_cpu_percent(20, 400, 2), 10.0);
    // Un proceso que satura un núcleo de 4 da el 100 % (como `top`).
    assert_eq!(process_cpu_percent(100, 400, 4), 100.0);
    assert_eq!(process_cpu_percent(5, 0, 4), 0.0);
    // Cero núcleos se toma como uno.
    assert_eq!(process_cpu_percent(50, 100, 0), 50.0);
}

#[test]
fn used_percent_calcula_lo_ocupado_y_se_acota() {
    assert_eq!(used_percent(1_000_000, 250_000), 75.0);
    assert_eq!(used_percent(3, 1), 66.7);
    assert_eq!(used_percent(0, 0), 0.0);
    assert_eq!(used_percent(100, 500), 0.0, "libre mayor que el total");
    assert_eq!(used_percent(100, 0), 100.0);
}

#[test]
fn process_mem_percent_es_el_rss_sobre_la_memoria_total() {
    // 256 páginas de 4096 bytes = 1024 kB sobre 1 000 000 kB.
    assert_eq!(process_mem_percent(256, 4096, 1_000_000), 0.1);
    assert_eq!(process_mem_percent(250_000, 4096, 1_000_000), 100.0);
    assert_eq!(
        process_mem_percent(500_000, 4096, 1_000_000),
        100.0,
        "acotado"
    );
    assert_eq!(process_mem_percent(256, 4096, 0), 0.0);
}

#[test]
fn round1_redondea_a_un_decimal() {
    assert_eq!(round1(2.34), 2.3);
    assert_eq!(round1(2.36), 2.4);
    assert_eq!(round1(99.96), 100.0);
    assert_eq!(round1(0.0), 0.0);
}

#[test]
fn truncate_bytes_respeta_los_limites_de_caracter() {
    assert_eq!(truncate_bytes("hola", 10), "hola");
    assert_eq!(truncate_bytes("hola", 4), "hola");
    assert_eq!(truncate_bytes("hola", 2), "ho");
    assert_eq!(truncate_bytes("hola", 0), "");
    // `é` ocupa dos bytes: cortar en 2 la partiría por la mitad.
    assert_eq!(truncate_bytes("aé", 2), "a");
    assert_eq!(truncate_bytes("aé", 3), "aé");
    // Un emoji de cuatro bytes no cabe en tres.
    assert_eq!(truncate_bytes("😀", 3), "");
    assert_eq!(truncate_bytes("😀", 4), "😀");
}

// ── La habilidad: metadatos ─────────────────────────────────────────────────────

#[test]
fn la_habilidad_declara_su_dominio_su_permiso_y_una_sola_herramienta() {
    let s = skill(&Arc::new(FakeSource::healthy()));
    assert_eq!(s.domain(), DOMAIN_STATUS);
    assert_eq!(s.permission(), "status");
    let names: Vec<String> = s.tools().into_iter().map(|t| t.name).collect();
    assert_eq!(names, ["read_system_status"]);
}

#[tokio::test(start_paused = true)]
async fn una_herramienta_desconocida_es_invalid_args() {
    let s = skill(&Arc::new(FakeSource::healthy()));
    assert_invalid(s.call("read_logs", &json!({}), &ctx()).await);
}

// ── La ventana de CPU ───────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn el_cpu_global_y_el_de_cada_proceso_salen_del_delta_entre_las_dos_muestras() {
    let source = Arc::new(
        FakeSource::healthy()
            .with_proc(10, "lento", "lento --a", (0, 20), 100)
            .with_proc(20, "pesado", "pesado --b", (0, 100), 100),
    );
    let result = result_json(run(&skill(&source), json!({})).await);
    // Δtotal = 400, Δocioso = 300 → 25 % global.
    assert_eq!(result["cpu"]["percent"], 25.0);
    assert_eq!(result["cpu"]["load1"], 0.52);
    assert_eq!(result["cpu"]["load5"], 0.41);
    assert_eq!(result["cpu"]["load15"], 0.30);
    let by_pid = |pid: u64| {
        result["processes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["pid"] == pid)
            .unwrap()
            .clone()
    };
    // 20/400 * 2 núcleos * 100 = 10 %; 100/400 * 2 * 100 = 50 %.
    assert_eq!(by_pid(10)["cpu_percent"], 10.0);
    assert_eq!(by_pid(20)["cpu_percent"], 50.0);
}

#[tokio::test(start_paused = true)]
async fn la_lectura_toma_dos_muestras_separadas_por_la_ventana_de_300_ms() {
    let source = Arc::new(FakeSource::healthy().with_proc(10, "a", "a", (0, 20), 100));
    let started = tokio::time::Instant::now();
    run(&skill(&source), json!({})).await.unwrap();
    assert!(
        started.elapsed() >= CPU_SAMPLE_WINDOW,
        "no esperó la ventana: {:?}",
        started.elapsed()
    );
    assert_eq!(CPU_SAMPLE_WINDOW, Duration::from_millis(300));
    assert_eq!(source.stat_calls.load(Ordering::SeqCst), 2);
    // Dos pasadas de la ventana y la re-verificación del `starttime` al leer el nombre.
    assert_eq!(source.pid_stat_calls.lock()[&10], 3);
    assert_eq!(source.list_pids_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn con_dos_muestras_iguales_el_cpu_da_cero_sin_dividir_por_cero() {
    let mut source = FakeSource::healthy().with_proc(10, "a", "a", (50, 50), 100);
    source.stats = vec![Some(stat_text(&[100, 0, 100, 700, 100, 0, 0, 0], 2))];
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    assert_eq!(result["cpu"]["percent"], 0.0);
    assert_eq!(result["processes"][0]["cpu_percent"], 0.0);
}

// ── Topes ───────────────────────────────────────────────────────────────────────

fn many_procs(count: u32) -> FakeSource {
    (1..=count).fold(FakeSource::healthy(), |source, pid| {
        source.with_proc(
            pid,
            &format!("p{pid}"),
            &format!("prog{pid} --flag"),
            (0, 4),
            10,
        )
    })
}

#[tokio::test(start_paused = true)]
async fn los_procesos_pedidos_se_recortan_a_cero_y_veinte() {
    let s = skill(&Arc::new(many_procs(30)));
    let len = |result: &Value| result["processes"].as_array().unwrap().len();
    assert_eq!(
        len(&result_json(run(&s, json!({"processes": 100})).await)),
        20
    );
    assert_eq!(
        len(&result_json(run(&s, json!({"processes": 20})).await)),
        20
    );
    assert_eq!(len(&result_json(run(&s, json!({"processes": 3})).await)), 3);
    assert_eq!(
        len(&result_json(run(&s, json!({"processes": -4})).await)),
        0
    );
    // Un flotante entero (lo que a veces manda un modelo) también vale.
    assert_eq!(
        len(&result_json(run(&s, json!({"processes": 2.0})).await)),
        2
    );
}

#[tokio::test(start_paused = true)]
async fn sin_processes_se_traen_cinco() {
    let s = skill(&Arc::new(many_procs(30)));
    for args in [json!({}), json!({"processes": null})] {
        let result = result_json(run(&s, args).await);
        assert_eq!(
            result["processes"].as_array().unwrap().len(),
            DEFAULT_PROCESSES
        );
    }
}

#[tokio::test(start_paused = true)]
async fn con_processes_cero_la_lista_va_vacia_y_no_se_muestrean_pids() {
    let source = Arc::new(many_procs(10));
    let result = result_json(run(&skill(&source), json!({"processes": 0})).await);
    assert_eq!(result["processes"], json!([]));
    assert_eq!(source.pid_stat_total(), 0, "no tenía que leer ningún pid");
    assert_eq!(source.list_pids_calls.load(Ordering::SeqCst), 0);
    // Lo demás sigue informándose.
    assert_eq!(result["cpu"]["percent"], 25.0);
    assert_eq!(result["memory"]["used_percent"], 75.0);
}

#[tokio::test(start_paused = true)]
async fn el_caso_normal_no_marca_truncated() {
    let result = result_json(run(&skill(&Arc::new(many_procs(8))), json!({"processes": 8})).await);
    assert_eq!(result["truncated"], false);
    assert_eq!(result["processes"].as_array().unwrap().len(), 8);
}

#[tokio::test(start_paused = true)]
async fn una_salida_que_pasa_el_tope_de_bytes_recorta_la_lista_y_marca_truncated() {
    // Caracteres de control: cada uno se escribe como `\u0001` (6 bytes) en el
    // JSON, así que 20 procesos pasan de largo los 16 KiB.
    let heavy = "\u{1}".repeat(300);
    let source = (1..=20).fold(FakeSource::healthy(), |source, pid| {
        source.with_proc(pid, "p", &heavy, (0, 4), 10)
    });
    let text = raw_text(run(&skill(&Arc::new(source)), json!({"processes": 20})).await);
    assert!(
        text.len() <= MAX_OUTPUT_BYTES,
        "la salida pasó el tope: {} bytes",
        text.len()
    );
    let result: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(result["truncated"], true);
    let kept = result["processes"].as_array().unwrap().len();
    assert!(
        kept > 0 && kept < 20,
        "se esperaba una lista recortada: {kept}"
    );
}

#[tokio::test(start_paused = true)]
async fn la_red_se_acota_a_dieciseis_interfaces_sin_contar_lo() {
    let mut source = FakeSource::healthy().with_net("lo", "unknown", 1, 1);
    for n in 0..30 {
        source = source.with_net(&format!("eth{n}"), "up", 10, 20);
    }
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    let network = result["network"].as_array().unwrap();
    assert_eq!(network.len(), MAX_NET_IFACES);
    assert!(network.iter().all(|n| n["name"] != "lo"));
}

// ── Redacción y truncado de la línea de comandos ────────────────────────────────

#[tokio::test(start_paused = true)]
async fn los_secretos_de_la_linea_de_comandos_no_salen() {
    let source = Arc::new(
        FakeSource::healthy()
            .with_proc(
                1,
                "cli",
                "cli --api-key=sk-live1234567890abcdef --verbose",
                (0, 1),
                1,
            )
            .with_proc(
                2,
                "curl",
                "curl -H Authorization: Bearer zzTOPSECRETzz9 https://x.example",
                (0, 1),
                1,
            )
            .with_proc(3, "app", "app token=hunter2hunter2 --port 80", (0, 1), 1),
    );
    let text = raw_text(run(&skill(&source), json!({})).await);
    for secret in ["sk-live", "1234567890abcdef", "TOPSECRET", "hunter2"] {
        assert!(!text.contains(secret), "se coló «{secret}»: {text}");
    }
    assert!(text.contains("«oculto»"), "{text}");
    // Lo que no es secreto queda.
    assert!(text.contains("--verbose"), "{text}");
    assert!(text.contains("--port 80"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn la_linea_de_comandos_se_recorta_a_256_bytes() {
    let long = "palabra ".repeat(100);
    let source = Arc::new(FakeSource::healthy().with_proc(1, "p", &long, (0, 1), 1));
    let result = result_json(run(&skill(&source), json!({})).await);
    let cmdline = result["processes"][0]["cmdline"].as_str().unwrap();
    assert_eq!(cmdline.len(), MAX_CMDLINE_BYTES);
    assert!(long.starts_with(cmdline));
}

#[tokio::test(start_paused = true)]
async fn se_redacta_antes_de_recortar_y_un_secreto_cortado_a_medias_no_se_filtra() {
    // El secreto empieza en el byte 250: si se recortara primero quedaría `sk-ABC`
    // (menos de ocho caracteres, que ya no es un secreto para el filtro) y se
    // vería. Redactando primero, lo que se recorta es el marcador.
    let cmdline = format!("{}sk-ABCDEFGHIJKLMNOP", "x ".repeat(125));
    assert_eq!(cmdline.find("sk-"), Some(250));
    let source = Arc::new(FakeSource::healthy().with_proc(1, "p", &cmdline, (0, 1), 1));
    let result = result_json(run(&skill(&source), json!({})).await);
    let out = result["processes"][0]["cmdline"].as_str().unwrap();
    assert!(out.len() <= MAX_CMDLINE_BYTES, "{} bytes", out.len());
    assert!(
        !out.contains("sk-"),
        "se filtró un pedazo del secreto: {out}"
    );
}

#[tokio::test(start_paused = true)]
async fn una_linea_de_comandos_vacia_o_ilegible_cae_al_nombre_del_proceso() {
    let mut source = FakeSource::healthy()
        .with_proc(1, "kworker", "", (0, 1), 1)
        .with_proc(2, "otro", "ignorada", (0, 1), 1);
    source.cmdlines.remove(&2); // ni siquiera se pudo leer
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    let by_pid = |pid: u64| {
        result["processes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["pid"] == pid)
            .unwrap()
            .clone()
    };
    assert_eq!(by_pid(1)["cmdline"], "kworker");
    assert_eq!(by_pid(2)["cmdline"], "otro");
}

#[tokio::test(start_paused = true)]
async fn sin_el_archivo_comm_el_nombre_sale_del_stat() {
    let mut source = FakeSource::healthy().with_proc(1, "mi proc", "", (0, 1), 1);
    source.comms.clear();
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    assert_eq!(result["processes"][0]["name"], "mi proc");
}

// ── Qué se expone y qué no ──────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn el_resultado_tiene_la_forma_documentada_y_nada_mas() {
    let source = Arc::new(
        FakeSource::healthy()
            .with_proc(1, "bash", "bash -l", (0, 1), 1)
            .with_battery(
                "BAT0",
                &[
                    ("type", "Battery"),
                    ("capacity", "87"),
                    ("status", "Discharging"),
                ],
            )
            .with_net("lo", "unknown", 5, 5)
            .with_net("wlan0", "up", 1000, 2000),
    );
    let result = result_json(run(&skill(&source), json!({})).await);
    assert_eq!(
        keys(&result),
        [
            "battery",
            "cpu",
            "memory",
            "network",
            "processes",
            "truncated"
        ]
    );
    assert_eq!(
        keys(&result["cpu"]),
        ["load1", "load15", "load5", "percent"]
    );
    assert_eq!(
        keys(&result["memory"]),
        [
            "available_kb",
            "swap_used_percent",
            "total_kb",
            "used_percent"
        ]
    );
    assert_eq!(keys(&result["battery"]), ["percent", "present", "status"]);
    assert_eq!(
        keys(&result["processes"][0]),
        ["cmdline", "cpu_percent", "mem_percent", "name", "pid"]
    );
    assert_eq!(
        keys(&result["network"][0]),
        ["name", "rx_bytes", "tx_bytes", "up"]
    );
    assert_eq!(result["memory"]["total_kb"], 1_000_000);
    assert_eq!(result["memory"]["available_kb"], 250_000);
    assert_eq!(result["memory"]["used_percent"], 75.0);
    assert_eq!(result["memory"]["swap_used_percent"], 25.0);
    assert_eq!(result["truncated"], false);
}

#[tokio::test(start_paused = true)]
async fn no_se_lee_ni_se_expone_exe_environ_cwd_uid_ip_ni_mac() {
    let source = Arc::new(
        FakeSource::healthy()
            .with_proc(1, "bash", "bash -l", (0, 1), 1)
            .with_battery(
                "BAT0",
                &[("type", "Battery"), ("capacity", "50"), ("status", "Full")],
            )
            .with_net("wlan0", "up", 1, 2),
    );
    let text = raw_text(run(&skill(&source), json!({})).await);
    // Ni en las claves ni en los valores.
    for forbidden in [
        "\"exe\"", "environ", "\"cwd\"", "\"uid\"", "\"user\"", "\"ip\"", "\"mac\"", "address",
        "inet",
    ] {
        assert!(!text.contains(forbidden), "apareció «{forbidden}»: {text}");
    }
    // Y la fuente sólo recibió pedidos de lo permitido: nunca `address`, `ipv4`…
    let net: HashSet<String> = source.net_stats_asked.lock().clone();
    assert_eq!(
        net,
        ["operstate", "rx_bytes", "tx_bytes"]
            .into_iter()
            .map(String::from)
            .collect()
    );
    let power: HashSet<String> = source.power_attrs_asked.lock().clone();
    let allowed: HashSet<String> = ["type", "capacity", "status"]
        .into_iter()
        .map(String::from)
        .collect();
    assert!(power.is_subset(&allowed), "{power:?}");
}

#[tokio::test(start_paused = true)]
async fn la_red_excluye_lo_y_informa_estado_y_contadores() {
    let source = Arc::new(
        FakeSource::healthy()
            .with_net("lo", "unknown", 9, 9)
            .with_net("eth0", "up", 1234, 5678)
            .with_net("wlan0", "down", 1, 2),
    );
    let result = result_json(run(&skill(&source), json!({})).await);
    assert_eq!(
        result["network"],
        json!([
            {"name": "eth0", "up": true, "rx_bytes": 1234, "tx_bytes": 5678},
            {"name": "wlan0", "up": false, "rx_bytes": 1, "tx_bytes": 2},
        ])
    );
}

// ── Validación de argumentos ────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn un_argumento_invalido_es_invalid_args_y_no_muestrea_nada() {
    let source = Arc::new(many_procs(3));
    let s = skill(&source);
    assert_invalid(run(&s, json!({"sort_by": "disk"})).await);
    assert_invalid(run(&s, json!({"sort_by": ""})).await);
    assert_invalid(run(&s, json!({"sort_by": 5})).await);
    assert_invalid(run(&s, json!({"sort_by": true})).await);
    assert_invalid(run(&s, json!({"sort_by": ["cpu"]})).await);
    assert_invalid(run(&s, json!({"processes": "abc"})).await);
    assert_invalid(run(&s, json!({"processes": true})).await);
    assert_invalid(run(&s, json!({"processes": {"n": 1}})).await);
    assert_eq!(source.stat_calls.load(Ordering::SeqCst), 0);
    assert_eq!(source.list_pids_calls.load(Ordering::SeqCst), 0);
}

fn two_sorted_procs() -> Arc<FakeSource> {
    // pid 10: mucha memoria, poco CPU. pid 20: poca memoria, mucho CPU.
    Arc::new(
        FakeSource::healthy()
            .with_proc(10, "memoria", "memoria", (0, 20), 100_000)
            .with_proc(20, "cpu", "cpu", (0, 100), 1_000),
    )
}

/// El resultado de una lectura con una fuente nueva: las muestras de la fuente de
/// mentira se gastan, así que cada lectura necesita la suya.
async fn sorted_pids(args: Value) -> Vec<u64> {
    pids_of(&result_json(run(&skill(&two_sorted_procs()), args).await))
}

#[tokio::test(start_paused = true)]
async fn sin_sort_by_se_ordena_por_memoria() {
    assert_eq!(sorted_pids(json!({})).await, [10, 20]);
    assert_eq!(sorted_pids(json!({"sort_by": "memory"})).await, [10, 20]);
    assert_eq!(sorted_pids(json!({"sort_by": null})).await, [10, 20]);
}

#[tokio::test(start_paused = true)]
async fn con_sort_by_cpu_se_ordena_por_cpu_y_el_tope_queda_con_los_primeros() {
    assert_eq!(sorted_pids(json!({"sort_by": "cpu"})).await, [20, 10]);
    assert_eq!(
        sorted_pids(json!({"sort_by": "cpu", "processes": 1})).await,
        [20]
    );
    assert_eq!(sorted_pids(json!({"processes": 1})).await, [10]);
}

#[tokio::test(start_paused = true)]
async fn a_igual_consumo_se_ordena_por_pid_ascendente() {
    for sort in ["cpu", "memory"] {
        let source = Arc::new(
            FakeSource::healthy()
                .with_proc(30, "c", "c", (0, 4), 10)
                .with_proc(10, "a", "a", (0, 4), 10)
                .with_proc(20, "b", "b", (0, 4), 10),
        );
        assert_eq!(
            pids_of(&result_json(
                run(&skill(&source), json!({"sort_by": sort})).await
            )),
            [10, 20, 30],
            "sort_by {sort}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn el_porcentaje_de_memoria_de_cada_proceso_es_su_rss_sobre_el_total() {
    let source = two_sorted_procs();
    let result = result_json(run(&skill(&source), json!({})).await);
    let expected = process_mem_percent(100_000, page_size_bytes(), 1_000_000);
    assert_eq!(result["processes"][0]["mem_percent"], expected);
}

// ── No disponible, nunca roto ───────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn sin_bateria_el_resultado_dice_present_false_y_no_falla() {
    for source in [
        FakeSource::healthy(),
        FakeSource::healthy().with_battery("AC", &[("type", "Mains"), ("online", "1")]),
    ] {
        let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
        assert_eq!(result["battery"], json!({"present": false}));
    }
}

#[tokio::test(start_paused = true)]
async fn con_bateria_se_informan_carga_y_estado_aunque_haya_una_fuente_de_corriente_antes() {
    let source = FakeSource::healthy()
        .with_battery("AC", &[("type", "Mains")])
        .with_battery(
            "BAT0",
            &[
                ("type", "Battery"),
                ("capacity", " 87 "),
                ("status", "Discharging"),
            ],
        );
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    assert_eq!(
        result["battery"],
        json!({"present": true, "percent": 87, "status": "Discharging"})
    );
}

#[tokio::test(start_paused = true)]
async fn una_bateria_sin_capacidad_legible_informa_percent_null() {
    let source = FakeSource::healthy().with_battery("BAT0", &[("type", "Battery")]);
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    assert_eq!(result["battery"]["present"], true);
    assert_eq!(result["battery"]["percent"], Value::Null);
}

#[tokio::test(start_paused = true)]
async fn sin_red_o_con_solo_lo_la_lista_de_red_va_vacia() {
    for source in [
        FakeSource::healthy(),
        FakeSource::healthy().with_net("lo", "unknown", 1, 1),
    ] {
        let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
        assert_eq!(result["network"], json!([]));
    }
}

#[tokio::test(start_paused = true)]
async fn si_faltan_stat_meminfo_y_loadavg_el_resultado_degrada_a_null_sin_error() {
    let mut source = FakeSource::healthy().with_proc(1, "p", "p", (0, 1), 10);
    source.stats = vec![None];
    source.meminfo = None;
    source.loadavg = None;
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    // Un «no se pudo leer» no se disfraza de cero.
    assert_eq!(result["cpu"]["percent"], Value::Null);
    for key in ["load1", "load5", "load15"] {
        assert_eq!(result["cpu"][key], Value::Null, "{key}");
    }
    for key in [
        "total_kb",
        "available_kb",
        "used_percent",
        "swap_used_percent",
    ] {
        assert_eq!(result["memory"][key], Value::Null, "{key}");
    }
    assert_eq!(result["processes"][0]["cpu_percent"], Value::Null);
    assert_eq!(result["processes"][0]["mem_percent"], Value::Null);
}

#[tokio::test(start_paused = true)]
async fn un_delta_cero_con_los_contadores_leidos_sigue_siendo_cero_por_ciento() {
    let mut source = FakeSource::healthy().with_proc(1, "p", "p", (5, 5), 10);
    source.stats = vec![Some(stat_text(&[100, 0, 100, 700, 100, 0, 0, 0], 2))];
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    assert_eq!(result["cpu"]["percent"], json!(0.0));
    assert_eq!(result["processes"][0]["cpu_percent"], json!(0.0));
    assert_ne!(result["cpu"]["percent"], Value::Null);
}

#[tokio::test(start_paused = true)]
async fn si_solo_una_de_las_dos_lecturas_de_proc_stat_falla_el_cpu_va_null() {
    let mut source = FakeSource::healthy();
    source.stats = vec![Some(stat_text(&[100, 0, 100, 700, 100, 0, 0, 0], 2)), None];
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    assert_eq!(result["cpu"]["percent"], Value::Null);
}

#[tokio::test(start_paused = true)]
async fn en_la_red_lo_ilegible_va_null_y_lo_leido_conserva_su_valor() {
    let mut source = FakeSource::healthy()
        .with_net("eth0", "up", 10, 20)
        .with_net("wlan0", "up", 1, 2);
    source
        .net_stats
        .remove(&("eth0".into(), "operstate".into()));
    source
        .net_stats
        .remove(&("wlan0".into(), "rx_bytes".into()));
    source
        .net_stats
        .insert(("wlan0".into(), "tx_bytes".into()), "no-es-numero".into());
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    assert_eq!(
        result["network"],
        json!([
            {"name": "eth0", "up": null, "rx_bytes": 10, "tx_bytes": 20},
            {"name": "wlan0", "up": true, "rx_bytes": null, "tx_bytes": null},
        ])
    );
}

// ── Frontera de privacidad: sólo los procesos del propio uid ────────────────────

#[tokio::test(start_paused = true)]
async fn solo_salen_los_procesos_del_propio_uid_y_no_se_lee_nada_de_los_demas() {
    let source = Arc::new(
        FakeSource::healthy()
            .with_proc(1, "mio", "mio --a", (0, 4), 10)
            .with_proc(2, "ajeno", "ajeno --b", (0, 400), 99_000)
            .with_proc(3, "root", "root --c", (0, 400), 99_000)
            .with_proc(4, "fantasma", "fantasma --d", (0, 400), 99_000)
            .with_proc(5, "tambien-mio", "tambien-mio", (0, 2), 5)
            .with_owner(2, Some(OWN_UID + 1))
            .with_owner(3, Some(0))
            .with_owner(4, None),
    );
    let text = raw_text(run(&skill(&source), json!({"processes": 20})).await);
    let result: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(pids_of(&result), [1, 5]);
    for foreign in ["ajeno", "root --c", "fantasma"] {
        assert!(!text.contains(foreign), "salió «{foreign}»: {text}");
    }
    // Ni siquiera se muestrearon ni se les leyó nombre o línea de comandos.
    for pid in [2, 3, 4] {
        assert!(
            !source.pid_stat_calls.lock().contains_key(&pid),
            "se leyó el stat del pid ajeno {pid}"
        );
        assert!(!source.cmdline_reads.lock().contains(&pid));
        assert!(!source.comm_reads.lock().contains(&pid));
    }
}

#[tokio::test(start_paused = true)]
async fn un_pid_de_dueno_desconocido_se_descarta_aunque_sea_el_mas_pesado() {
    let source = Arc::new(
        FakeSource::healthy()
            .with_proc(1, "chico", "chico", (0, 1), 1)
            .with_proc(2, "enorme", "enorme", (0, 400), 900_000)
            .with_owner(2, None),
    );
    let result = result_json(run(&skill(&source), json!({})).await);
    assert_eq!(pids_of(&result), [1]);
}

// ── Redacción a nivel de argumento (valores con espacios) ───────────────────────

#[test]
fn redact_cmdline_tacha_el_valor_entero_aunque_traiga_espacios() {
    let cases: [(&[&str], &[&str]); 5] = [
        (
            &["mysql", "--password", "violet meadow"],
            &["violet", "meadow"],
        ),
        (&["app", "DB_PASSWORD=violet meadow"], &["violet", "meadow"]),
        (&["app", "--token=violet meadow"], &["violet", "meadow"]),
        (
            &["tool", "--api-key", "violet meadow rain"],
            &["violet", "meadow", "rain"],
        ),
        (&["mysqldump", "-pviolet meadow"], &["violet", "meadow"]),
    ];
    for (args, secrets) in cases {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let out = redact_cmdline(&args);
        for secret in secrets {
            assert!(!out.contains(secret), "se coló «{secret}» en «{out}»");
        }
        assert!(out.contains("«oculto»"), "{out}");
    }
}

#[test]
fn redact_cmdline_solo_come_el_argumento_siguiente_y_deja_el_resto() {
    let args: Vec<String> = ["mysql", "--password", "violet meadow", "--host", "db"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(redact_cmdline(&args), "mysql --password «oculto» --host db");
}

#[tokio::test(start_paused = true)]
async fn por_la_herramienta_un_secreto_con_espacios_no_sale() {
    let source = Arc::new(
        FakeSource::healthy()
            .with_argv(
                1,
                "mysql",
                &["mysql", "--password", "violet meadow"],
                (0, 1),
                1,
            )
            .with_argv(2, "app", &["app", "DB_PASSWORD=violet meadow"], (0, 1), 1),
    );
    let text = raw_text(run(&skill(&source), json!({})).await);
    assert!(!text.contains("violet"), "{text}");
    assert!(!text.contains("meadow"), "{text}");
    assert!(text.contains("«oculto»"), "{text}");
}

// ── Reúso de pid ────────────────────────────────────────────────────────────────

fn start_sample(pid: u32, jiffies: u64, starttime: u64) -> Option<String> {
    Some(pid_stat_with_start(pid, "p", jiffies, 0, 10, starttime))
}

#[tokio::test(start_paused = true)]
async fn un_pid_reusado_entre_las_dos_muestras_se_descarta() {
    let source = FakeSource::healthy()
        .with_proc(1, "estable", "estable", (0, 4), 10)
        .with_proc(2, "reusado", "reusado", (0, 4), 10)
        .with_pid_samples(
            2,
            vec![
                start_sample(2, 100, 1000),
                start_sample(2, 3, 5000),
                // La relectura vuelve a coincidir con la primera: sólo la 2.ª pasada
                // delata el reúso.
                start_sample(2, 3, 1000),
            ],
        );
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    assert_eq!(pids_of(&result), [1]);
}

#[tokio::test(start_paused = true)]
async fn un_pid_reusado_al_releer_el_nombre_de_los_elegidos_se_descarta() {
    let source = Arc::new(
        FakeSource::healthy()
            .with_proc(1, "estable", "estable", (0, 4), 10)
            .with_proc(2, "reusado", "reusado", (0, 4), 10)
            .with_proc(3, "desaparece", "desaparece", (0, 4), 10)
            .with_pid_samples(
                2,
                vec![
                    start_sample(2, 0, 1000),
                    start_sample(2, 4, 1000),
                    start_sample(2, 1, 9999),
                ],
            )
            .with_pid_samples(
                3,
                vec![start_sample(3, 0, 1000), start_sample(3, 4, 1000), None],
            ),
    );
    let result = result_json(run(&skill(&source), json!({})).await);
    assert_eq!(pids_of(&result), [1]);
}

#[test]
fn parse_pid_stat_lee_el_starttime_del_campo_22() {
    let stat = parse_pid_stat(&pid_stat_with_start(9, "x y", 1, 2, 3, 424_242)).unwrap();
    assert_eq!(stat.starttime, 424_242);
    assert_eq!(stat.rss_pages, 3);
    assert_eq!(stat.jiffies, 3);
}

// ── Ventana de CPU alineada ─────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn las_dos_pasadas_por_proceso_van_pegadas_a_las_dos_lecturas_de_proc_stat() {
    let source = Arc::new(
        FakeSource::healthy()
            .with_proc(1, "a", "a", (0, 4), 10)
            .with_proc(2, "b", "b", (0, 8), 10),
    );
    run(&skill(&source), json!({"processes": 2})).await.unwrap();
    let events = source.events.lock().clone();
    // stat, pids (1.ª pasada), stat, pids (2.ª pasada): antes de memoria, carga,
    // batería o red.
    assert_eq!(
        events[..6],
        ["stat", "pid:1", "pid:2", "stat", "pid:1", "pid:2"]
    );
    for later in ["meminfo", "loadavg", "power", "net"] {
        let at = events.iter().position(|e| e == later).unwrap();
        assert!(at >= 6, "{later} se leyó dentro de la ventana: {events:?}");
    }
}
#[tokio::test(start_paused = true)]
async fn un_proceso_que_desaparece_a_mitad_o_ilegible_se_saltea_sin_error() {
    let mut source = FakeSource::healthy()
        .with_proc(1, "vive", "vive", (0, 4), 10)
        .with_proc(2, "muere", "muere", (0, 4), 10)
        .with_proc(3, "roto", "roto", (0, 4), 10);
    source.pid_stats.get_mut(&2).unwrap()[1] = None;
    source.pid_stats.get_mut(&3).unwrap()[1] = Some("basura".into());
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    assert_eq!(pids_of(&result), [1]);
}

// ── probe ───────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn el_probe_da_verdadero_con_stat_y_meminfo_validos() {
    assert!(skill(&Arc::new(FakeSource::healthy())).probe().await);
}

#[tokio::test]
async fn el_probe_da_falso_si_proc_stat_no_se_lee_o_no_parsea() {
    for stats in [vec![None], vec![Some("basura sin cpu\n".to_owned())]] {
        let mut source = FakeSource::healthy();
        source.stats = stats;
        assert!(!skill(&Arc::new(source)).probe().await);
    }
}

#[tokio::test]
async fn el_probe_da_falso_si_meminfo_falta_o_no_trae_memoria_total() {
    for meminfo in [None, Some("MemFree: 1 kB\n".to_owned())] {
        let mut source = FakeSource::healthy();
        source.meminfo = meminfo;
        assert!(!skill(&Arc::new(source)).probe().await);
    }
}

#[tokio::test]
async fn la_bateria_o_la_red_ausentes_no_vuelven_falso_al_probe() {
    // `healthy` no tiene ni batería ni red.
    let source = FakeSource::healthy();
    assert!(source.list_power_supply().is_empty() && source.list_net_ifaces().is_empty());
    assert!(skill(&Arc::new(source)).probe().await);
}

#[tokio::test(start_paused = true)]
async fn un_loadavg_ilegible_da_cargas_null_y_uno_valido_da_numeros() {
    let mut source = FakeSource::healthy();
    source.loadavg = Some("a b c\n".into());
    let result = result_json(run(&skill(&Arc::new(source)), json!({})).await);
    assert_eq!(result["cpu"]["load1"], Value::Null);
    assert_eq!(
        result["cpu"]["percent"], 25.0,
        "lo demás sigue informándose"
    );
}

// ── Redacción de la línea de comandos por banderas ──────────────────────────────

const SPACE_SECRETS: [(&str, &str); 4] = [
    ("mysql --password hunter2", "hunter2"),
    ("curl --token abcd1234", "abcd1234"),
    ("tool --api-key sk-liveSECRET", "sk-liveSECRET"),
    ("mysqldump -phunter2", "hunter2"),
];

#[test]
fn redact_cmdline_tacha_el_valor_de_las_banderas_sensibles_separado_por_espacio_o_pegado() {
    let cases = [
        ("mysql --password hunter2 --host db", "hunter2"),
        ("curl --token abcd1234 https://x.example", "abcd1234"),
        ("tool --api-key sk-liveSECRET", "sk-liveSECRET"),
        ("mysqldump -phunter2 basedatos", "hunter2"),
        ("a --passwd p4ssw0rdX", "p4ssw0rdX"),
        ("a --pass p4ssw0rdX", "p4ssw0rdX"),
        ("a --apikey kkkk1111", "kkkk1111"),
        ("a --key kkkk1111", "kkkk1111"),
        ("a --secret ssss2222", "ssss2222"),
        ("a --access-token tttt3333", "tttt3333"),
        ("a --client-secret cccc4444", "cccc4444"),
        ("a --password=igual5555", "igual5555"),
        ("a --token=igual6666", "igual6666"),
    ];
    for (cmdline, secret) in SPACE_SECRETS.iter().chain(cases.iter()) {
        let out = redact_cmdline(&argv(cmdline));
        assert!(!out.contains(secret), "se coló «{secret}» en «{out}»");
        assert!(out.contains("«oculto»"), "sin marcador en «{out}»");
    }
}

#[test]
fn redact_cmdline_deja_intacto_lo_que_no_es_secreto() {
    let out = redact_cmdline(&argv("mysql --password hunter2 --host db --verbose"));
    assert!(out.starts_with("mysql --password "), "{out}");
    assert!(out.contains("--host db --verbose"), "{out}");
    for plain in [
        "bash -l",
        "sshd -D -f /etc/ssh/sshd_config",
        "firefox --new-window",
    ] {
        assert_eq!(redact_cmdline(&argv(plain)), plain);
    }
}

#[test]
fn redact_cmdline_no_tacha_banderas_que_solo_se_parecen_a_una_contrasena() {
    // `-P` es el puerto de mysql, y `--port`, `--path`, `--pid`, `--profile` no son
    // secretos: ocultarlos esconde datos útiles para diagnosticar.
    for plain in [
        "mysql -P 3306 -h db",
        "app --port 80",
        "app --path /srv",
        "app --pid 5",
        "app --profile dev",
    ] {
        assert_eq!(redact_cmdline(&argv(plain)), plain);
    }
}

#[tokio::test(start_paused = true)]
async fn las_banderas_sensibles_con_valor_separado_no_salen_por_la_herramienta() {
    let mut source = FakeSource::healthy();
    for (i, (cmdline, _)) in SPACE_SECRETS.iter().enumerate() {
        source = source.with_proc(i as u32 + 1, "p", cmdline, (0, 1), 1);
    }
    let text = raw_text(run(&skill(&Arc::new(source)), json!({})).await);
    for (_, secret) in SPACE_SECRETS {
        assert!(!text.contains(secret), "se coló «{secret}»: {text}");
    }
    assert!(text.contains("«oculto»"), "{text}");
}

#[tokio::test(start_paused = true)]
async fn un_secreto_con_valor_separado_cortado_por_el_limite_no_se_filtra_a_medias() {
    // `--password ` termina en el byte 251: el valor empieza ahí y el corte de 256
    // lo partiría en `hunte`. Si se recortara antes de redactar, se vería.
    let cmdline = format!("{}--password hunter2secreto", "x ".repeat(120));
    assert_eq!(cmdline.find("hunter2"), Some(251));
    let source = Arc::new(FakeSource::healthy().with_proc(1, "p", &cmdline, (0, 1), 1));
    let result = result_json(run(&skill(&source), json!({})).await);
    let out = result["processes"][0]["cmdline"].as_str().unwrap();
    assert!(out.len() <= MAX_CMDLINE_BYTES, "{} bytes", out.len());
    assert!(
        !out.contains("hunte"),
        "se filtró un pedazo del secreto: {out}"
    );
}

// ── Orden por valor crudo y top-N en dos fases ──────────────────────────────────

/// Muchísimos jiffies de delta total: un jiffy de diferencia entre procesos no
/// cambia el porcentaje redondeado a un decimal.
fn big_total_delta(mut source: FakeSource) -> FakeSource {
    source.stats = vec![
        Some(stat_text(&[0, 0, 0, 0, 0, 0, 0, 0], 2)),
        Some(stat_text(&[50_000, 0, 50_000, 0, 0, 0, 0, 0], 2)),
    ];
    source
}

#[tokio::test(start_paused = true)]
async fn el_orden_por_cpu_usa_el_valor_crudo_y_no_el_porcentaje_redondeado() {
    // pid 10 usó 10 jiffies y pid 20 usó 11: los dos muestran el mismo porcentaje
    // (redondeado), pero el de más consumo real es el 20.
    let source = big_total_delta(
        FakeSource::healthy()
            .with_proc(10, "a", "a", (0, 10), 100)
            .with_proc(20, "b", "b", (0, 11), 100),
    );
    let result = result_json(run(&skill(&Arc::new(source)), json!({"sort_by": "cpu"})).await);
    let [first, second] = [&result["processes"][0], &result["processes"][1]];
    assert_eq!(first["cpu_percent"], second["cpu_percent"], "premisa");
    assert_eq!(pids_of(&result), [20, 10]);
}

#[tokio::test(start_paused = true)]
async fn el_orden_por_memoria_usa_el_rss_crudo_y_no_el_porcentaje_redondeado() {
    // 10 y 11 páginas de rss sobre 1 000 000 kB: el mismo porcentaje redondeado.
    let source = FakeSource::healthy()
        .with_proc(10, "a", "a", (0, 4), 10)
        .with_proc(20, "b", "b", (0, 4), 11);
    let result = result_json(run(&skill(&Arc::new(source)), json!({"sort_by": "memory"})).await);
    let [first, second] = [&result["processes"][0], &result["processes"][1]];
    assert_eq!(first["mem_percent"], second["mem_percent"], "premisa");
    assert_eq!(pids_of(&result), [20, 10]);
}

#[tokio::test(start_paused = true)]
async fn solo_de_los_n_elegidos_se_leen_comm_y_cmdline() {
    let source = Arc::new(many_procs(30));
    let result = result_json(run(&skill(&source), json!({"processes": 3})).await);
    let chosen = pids_of(&result);
    assert_eq!(chosen.len(), 3);
    let mut cmdline_reads = source.cmdline_reads.lock().clone();
    let mut comm_reads = source.comm_reads.lock().clone();
    cmdline_reads.sort_unstable();
    comm_reads.sort_unstable();
    let expected: Vec<u32> = chosen.iter().map(|pid| *pid as u32).collect::<Vec<_>>();
    let mut expected_sorted = expected.clone();
    expected_sorted.sort_unstable();
    assert_eq!(cmdline_reads, expected_sorted);
    assert_eq!(comm_reads, expected_sorted);
    // Lo barato (stat) sí se muestreó de todos, dos veces, y de los tres elegidos una
    // tercera vez para re-verificar el `starttime`.
    assert_eq!(source.pid_stat_total(), 60 + 3);
}

// ── Estabilidad del listado de directorios ──────────────────────────────────────

#[test]
fn list_dir_names_devuelve_los_nombres_ordenados() {
    let dir = std::env::temp_dir().join(format!("vasak-estado-orden-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for name in (0..20).map(|n| format!("eth{n:02}")) {
        std::fs::write(dir.join(&name), "").unwrap();
    }
    let names = list_dir_names(dir.to_str().unwrap());
    let _ = std::fs::remove_dir_all(&dir);
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names.len(), 20);
    assert_eq!(names, sorted);
    assert!(list_dir_names("/no/existe/seguro").is_empty());
}
