//! Odtwarzanie poleceń Vulkana z protokołu na prawdziwym sterowniku serwera.
//!
//! Każde polecenie wywołujemy uniwersalnym thunkiem: wszystkie parametry całkowite i wskaźniki idą jako `u64`
//! (6 pierwszych w rejestrach, reszta na stosie, zgodnie z System V x86_64), a `float`/`double` w rejestrach `xmm`.
//! Dzięki temu jedna ścieżka obsługuje każde polecenie opisane w metadanych, bez ręcznych funkcji na polecenie.
//!
//! Zaufanie: uwierzytelniony klient może wysłać polecenia niepoprawne wg Vulkana (np. kopie poza zakresem), a bez
//! warstw walidacyjnych sterownik może wtedy zawiesić proces. Granicą zaufania jest token (patrz AGENTS.md).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_void, CString};
use std::sync::Arc;

use gpu_proto::meta::{find_command, CommandMeta, Elem, Ret, Shape};
use gpu_vkcodec::codec::{arg_uint, decode_command, encode_out_params, out_handles, Ctx, DecodedCommand, Identity};
use gpu_vkcodec::CodecError;
use gpu_wire::{Decoder, Encoder};

use crate::handler::DeltaItem;
use crate::handler::ERR_UNKNOWN;
use crate::vk::loader::{LibVulkan, VkInstance};
use crate::vk::registry::{Entry, Registry};

mod copy;

const MAX_INTS: usize = 14;
const MAX_FLOATS: usize = 8;
const VK_WHOLE_SIZE: u64 = u64::MAX;
const ST_MAPPED_MEMORY_RANGE: u32 = 6;

type Thunk = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, f64, f64, f64, f64, f64, f64, f64, f64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;

/// Wywołuje funkcję C z parametrami całkowitymi `ints` i zmiennoprzecinkowymi `floats` (kolejność jak w deklaracji).
///
/// # Safety
/// `f` musi być wskaźnikiem na funkcję o zgodnej liczbie i rodzajach parametrów, a wskaźniki w `ints` poprawne.
#[inline(never)]
pub unsafe fn call_thunk(f: *const c_void, ints: &[u64], floats: &[f64]) -> Option<u64> {
    if ints.len() > MAX_INTS || floats.len() > MAX_FLOATS {
        return None;
    }
    let mut i = [0u64; MAX_INTS];
    i[..ints.len()].copy_from_slice(ints);
    let mut x = [0f64; MAX_FLOATS];
    x[..floats.len()].copy_from_slice(floats);
    // `black_box`: kompilator nie może założyć, co jest pod wskaźnikiem (nowy LLVM przy znanej funkcji o innej sygnaturze gubił argumenty stosowe).
    let t: Thunk = std::mem::transmute::<*const c_void, Thunk>(std::hint::black_box(f));
    Some(t(i[0], i[1], i[2], i[3], i[4], i[5], x[0], x[1], x[2], x[3], x[4], x[5], x[6], x[7], i[6], i[7], i[8], i[9], i[10], i[11], i[12], i[13]))
}

/// Tłumacz uchwytów, który zapamiętuje identyfikatory z sieci (do wyrejestrowania po `vkDestroy*`/`vkFree*`).
struct Recording<'a> {
    reg: &'a Registry,
    seen: RefCell<Vec<u64>>,
}

impl Ctx for Recording<'_> {
    fn handle_to_wire(&self, ty: &str, raw: u64) -> Result<u64, CodecError> {
        self.reg.handle_to_wire(ty, raw)
    }
    fn wire_to_handle(&self, ty: &str, wire: u64) -> Result<u64, CodecError> {
        self.seen.borrow_mut().push(wire);
        let r = self.reg.wire_to_handle(ty, wire);
        if r.is_err() {
            // Typ nieznanego uchwytu pozwala odróżnić zestaw deskryptorów od potoku, obrazu itd.
            eprintln!("replay: nieznany uchwyt {wire} typu {ty}");
        }
        r
    }
}

/// Nazwa polecenia z pierwszych dwóch bajtów (kod operacji) fragmentu strumienia: do komunikatów o błędach dekodowania.
fn peek_name(data: &[u8]) -> &'static str {
    data.get(..2).map(|b| u16::from_le_bytes([b[0], b[1]])).and_then(|op| gpu_proto::meta::COMMANDS.get(op as usize)).map_or("?", |c| c.name)
}

/// Czas wykonania poleceń na serwerze według nazwy (liczba, ns) i czas samego dekodowania: do rankingu w logu statystyk.
#[derive(Default)]
struct CmdTimes {
    by_name: HashMap<&'static str, (u64, u64)>,
    decode_ns: u64,
}

impl CmdTimes {
    fn merge(&mut self, o: CmdTimes) {
        self.decode_ns += o.decode_ns;
        for (k, (n, ns)) in o.by_name {
            let e = self.by_name.entry(k).or_insert((0, 0));
            e.0 += n;
            e.1 += ns;
        }
    }
}

static CMD_TIMES: std::sync::LazyLock<std::sync::Mutex<CmdTimes>> = std::sync::LazyLock::new(|| std::sync::Mutex::new(CmdTimes::default()));

/// Ranking poleceń według łącznego czasu wykonania w `Replayer::execute`: `nazwa liczba ms (średnio µs)`, oraz czas dekodowania.
/// Czas (ns) składników zapisu pamięci: prefiks+rozpakowanie, crc32c, kopia do pamięci odwzorowanej, kopia do lustra, skróty stron, flush.
pub static MW_NS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Pomiar po stronie serwera (`GPU_RENDERD_STATS`): czas od powrotu `vkQueueSubmit2` do osiągnięcia wartości sygnalizowanego semafora czasowego, czyli kolejka GPU plus
/// wykonanie, bez sieci i bez czekania w kolejce żądań. Wątek odpytujący co 200 µs woła `vkGetSemaphoreCounterValue`. Przedziały [<2,<5,<10,<20,<40,<80,>=80 ms].
struct Pending {
    dev: u64,
    sem: u64,
    val: u64,
    t: std::time::Instant,
    f: usize,
}
static PENDING: std::sync::Mutex<Vec<Pending>> = std::sync::Mutex::new(Vec::new());
static SUBMIT_LAT: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];
static SUBMIT_LAT_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Diagnostyka pomiaru: [wywołania note_submit, wpisy dodane, błędy odpytania, wpisy po limicie wieku].
static SUBMIT_DBG: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

fn start_poller() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().name("renderd-sublat".into()).spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_micros(200));
            let mut g = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            g.retain(|p| {
                // SAFETY: `f` to `vkGetSemaphoreCounterValue` tej instancji; uchwyty pochodzą z udanego `vkQueueSubmit2` i są ważne, dopóki urządzenie żyje
                // (po zniszczeniu urządzenia wywołanie zwróci błąd albo ostatnia wartość; wpis i tak zniknie po limicie wieku).
                let mut v = 0u64;
                let r = unsafe { std::mem::transmute::<usize, unsafe extern "C" fn(u64, u64, *mut u64) -> i32>(p.f)(p.dev, p.sem, &mut v) };
                let age = p.t.elapsed();
                if r != 0 {
                    SUBMIT_DBG[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                } else if v < p.val && age >= std::time::Duration::from_secs(5) {
                    SUBMIT_DBG[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if r == 0 && v >= p.val {
                    let us = age.as_micros() as u64;
                    let b = [2000u64, 5000, 10_000, 20_000, 40_000, 80_000].iter().position(|l| us < *l).unwrap_or(6);
                    SUBMIT_LAT[b].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    SUBMIT_LAT[7].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    SUBMIT_LAT_US.fetch_add(us, std::sync::atomic::Ordering::Relaxed);
                    return false;
                }
                r == 0 && age < std::time::Duration::from_secs(5)
            });
        });
    });
}

pub fn submit_lat_report() -> String {
    let n = SUBMIT_LAT[7].load(std::sync::atomic::Ordering::Relaxed);
    let d: Vec<u64> = SUBMIT_DBG.iter().map(|a| a.load(std::sync::atomic::Ordering::Relaxed)).collect();
    if n == 0 {
        return format!("brak (diagnostyka [wywołania, wpisy, błędy odpytania, przeterminowane]: {d:?})");
    }
    let b: Vec<u64> = (0..7).map(|i| SUBMIT_LAT[i].load(std::sync::atomic::Ordering::Relaxed)).collect();
    format!("{n} zgłoszeń, średnio {} µs; przedziały [<2, <5, <10, <20, <40, <80, >=80 ms]: {b:?}", SUBMIT_LAT_US.load(std::sync::atomic::Ordering::Relaxed) / n)
}

pub fn mw_report() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    let v: Vec<u64> = MW_NS.iter().map(|a| a.load(Relaxed) / 1_000_000).collect();
    format!("zapis pamięci wg składników (ms): rozpakowanie {}, crc {}, kopia do pamięci GPU {}, lustro {}, skróty stron {}, flush {}", v[0], v[1], v[2], v[3], v[4], v[5])
}

/// Pomiary czasu (`GPU_RENDERD_STATS`) kosztują `clock_gettime` przy KAŻDYM poleceniu (profil perf: 8% wątku obsługi przy 40 mln poleceń na przebieg),
/// więc bez flagi nie mierzymy wcale.
fn stats_on() -> bool {
    static E: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *E.get_or_init(|| std::env::var_os("GPU_RENDERD_STATS").is_some())
}

fn tick() -> Option<std::time::Instant> {
    stats_on().then(std::time::Instant::now)
}

fn ns_since(t: Option<std::time::Instant>) -> u64 {
    t.map_or(0, |t| t.elapsed().as_nanos() as u64)
}

/// Cykl życia urządzeń (`vkCreateDevice`, `vkDestroyDevice`, sprzątanie sesji) jest szeregowany w całym procesie, a po zniszczeniu urządzenia następne tworzenie
/// czeka `GPU_RENDERD_DEVICE_GAP_MS` (domyślnie 250 ms). Powód: w dzienniku serwera WSZYSTKIE 6 zdarzeń `VK_ERROR_DEVICE_LOST` dnia 2026-11-21 wystąpiły w
/// `vkCreateDevice` tuż po zamknięciu poprzedniego połączenia (sprzątanie jego urządzenia w innym wątku), a Xid 32 wywoływało też natychmiastowe
/// create+destroy w sondzie startowej; sterownik NVIDIA wygląda na wrażliwy na nakładanie się tworzenia i niszczenia kontekstów. Nie zweryfikowane na
/// prawdziwych startach gry w chwili dodania (test syntetyczny vkcube nie odtwarza Xid).
static DEVICE_LIFECYCLE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

fn device_gap() -> std::time::Duration {
    static V: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    std::time::Duration::from_millis(*V.get_or_init(|| std::env::var("GPU_RENDERD_DEVICE_GAP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(250)))
}

/// Blokada cyklu życia; przy tworzeniu (`create`) czeka, aż od ostatniego zniszczenia minie odstęp.
fn lifecycle_lock(create: bool) -> Option<std::sync::MutexGuard<'static, Option<std::time::Instant>>> {
    // Limit czekania na blokadę (8 s): sprzątanie poprzedniej sesji potrafi utknąć w `vkDestroyDevice` sterownika NVIDIA (100% CPU, 2026-11-22, Shadow of the Tomb Raider po
    // błędzie sesji), a bez limitu cała nowa gra czekała na nie w nieskończoność; po limicie idziemy dalej bez blokady (jak przed 0.3.55).
    let t_wait = std::time::Instant::now();
    let g = loop {
        match DEVICE_LIFECYCLE.try_lock() {
            Ok(g) => break g,
            Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if t_wait.elapsed() > std::time::Duration::from_secs(8) {
                    eprintln!("gpu-renderd: blokada cyklu życia urządzeń zajęta ponad 8 s (zawieszone sprzątanie sesji?), kontynuuję bez niej");
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    };
    if create {
        if let Some(t) = *g {
            let gap = device_gap();
            let el = t.elapsed();
            if el < gap {
                std::thread::sleep(gap - el);
            }
        }
    }
    Some(g)
}

/// Wykonuje `f` pod blokadą cyklu życia (przy `create` po odstępie od ostatniego zniszczenia) i zapisuje czas końca; używane też do `vkDestroyInstance`
/// w `backend.rs` (krótkie sesje sond tworzą i zamykają instancje w trakcie `vkCreateDevice` gry).
pub(crate) fn with_lifecycle<R>(create: bool, f: impl FnOnce() -> R) -> R {
    let mut g = lifecycle_lock(create);
    let r = f();
    if let Some(g) = g.as_mut() {
        **g = Some(std::time::Instant::now());
    }
    r
}

/// Po `VK_ERROR_DEVICE_LOST` sterownik NVIDIA zostaje w złym stanie (błąd Xid 32 w dzienniku jądra; kolejne `vkCreateDevice` wisiały 126 s i kończyły się tym samym błędem),
/// więc proces kończy się po chwili (na dostarczenie odpowiedzi błędu do klienta) i pozostaje zrestartować go nadzorcy (systemd `--user`, `Restart=always`).
/// `GPU_RENDERD_EXIT_ON_LOST=0` wyłącza.
fn device_lost_exit(cmd: &str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if std::env::var("GPU_RENDERD_EXIT_ON_LOST").map(|v| v == "0").unwrap_or(false) {
        return;
    }
    ONCE.call_once(|| {
        eprintln!("gpu-renderd: {cmd} zwróciło VK_ERROR_DEVICE_LOST; proces kończy się za 3 s (restart przez nadzorcę), bo sterownik jest w złym stanie");
        let _ = std::thread::Builder::new().name("lost-exit".into()).spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            std::process::exit(75);
        });
    });
}

/// Rodzaje obiektów potomnych urządzenia w kolejności niszczenia (zależne przed tymi, od których zależą).
const CHILD_KINDS_IN_DESTROY_ORDER: [&str; 21] = [
    "VkPipeline",
    "VkFramebuffer",
    "VkRenderPass",
    "VkPipelineLayout",
    "VkShaderModule",
    "VkImageView",
    "VkBufferView",
    "VkSampler",
    "VkImage",
    "VkBuffer",
    "VkDescriptorPool",
    "VkDescriptorSetLayout",
    "VkDescriptorUpdateTemplate",
    "VkCommandPool",
    "VkQueryPool",
    "VkFence",
    "VkSemaphore",
    "VkEvent",
    "VkPipelineCache",
    "VkSamplerYcbcrConversion",
    "VkPrivateDataSlot",
];

pub fn cmd_times_report() -> String {
    let t = CMD_TIMES.lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<_> = t.by_name.iter().collect();
    v.sort_by_key(|(_, (_, ns))| std::cmp::Reverse(*ns));
    let top: Vec<String> = v.iter().take(10).map(|(n, (c, ns))| format!("{} {}x {}ms ({:.1}µs)", n.trim_start_matches("vk"), c, ns / 1_000_000, *ns as f64 / 1e3 / (*c).max(1) as f64)).collect();
    format!("dekodowanie {} ms; {}", t.decode_ns / 1_000_000, top.join("; "))
}


/// `GPU_RENDERD_PIPELINE_CACHE=1`: pamięć podręczna potoków przeżywa restarty gry i serwera. ICD nie zwraca grze danych z `vkGetPipelineCacheData`
/// (zależą od sterownika), więc gra zaczyna z pustą pamięcią i kompiluje wszystkie potoki od nowa; sterownik NVIDII na tym serwerze nie zapisuje też własnego cache na dysku.
fn pcache_enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("GPU_RENDERD_PIPELINE_CACHE").is_ok_and(|v| v == "1"))
}

fn pcache_file() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME").map(std::path::PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache"))).unwrap_or_else(|| std::path::PathBuf::from("."));
    base.join("gpu-renderd").join("pipeline-cache.bin")
}

static PCACHE_IO: std::sync::Mutex<()> = std::sync::Mutex::new(());

thread_local! {
    /// Jeden kontekst dekompresji zstd na wątek (świeży `DCtx::create()` przy każdej ramce alokował i zwalniał ok. 1 MB struktur wewnętrznych).
    static DCTX: std::cell::RefCell<Option<zstd::zstd_safe::DCtx<'static>>> = const { std::cell::RefCell::new(None) };
}

/// Rozpakowanie zstd z prefiksem (treść lustra jako słownik) na trwałym kontekście wątku; pojemność `raw` ogranicza rozmiar wyniku.
fn zstd_pfx_decompress(prefix: &[u8], data: &[u8], raw: &mut Vec<u8>) -> bool {
    DCTX.with(|c| {
        let mut g = c.borrow_mut();
        let dctx = g.get_or_insert_with(zstd::zstd_safe::DCtx::create);
        // SAFETY: prefiks jest używany tylko w `decompress` poniżej; `reset(SessionOnly)` zaraz potem zrywa odwołanie.
        let p: &'static [u8] = unsafe { std::mem::transmute::<&[u8], &'static [u8]>(prefix) };
        let ok = dctx.ref_prefix(p).is_ok() && dctx.decompress(raw, data).is_ok();
        let _ = dctx.reset(zstd::zstd_safe::ResetDirective::SessionOnly);
        ok
    })
}

pub struct Replayer {
    lib: Arc<LibVulkan>,
    pub registry: Registry,
    instance: VkInstance,
    fns: HashMap<u16, *const c_void>,
    maps: HashMap<u64, *mut u8>,
    /// Widok dla połączenia odczytów: lustro tabeli `maps` (patrz `readview`).
    read_view: Option<std::sync::Arc<crate::readview::ReadView>>,
    /// Lustro "ostatnio przesłane w to miejsce" po pamięci (RAM serwera), słownik dla zapisów `MemWriteZstdPfx`: zeros na początku, każdy zapis pamięci
    /// kopiuje tu swoje bajty, więc jest identyczne z lustrem klienta niezależnie od tego, co GPU zrobiło z pamięcią.
    mirror: HashMap<u64, Vec<u8>>,
    /// Stan stron pamięci znany klientowi (do odczytu samych różnic).
    pages: HashMap<u64, gpu_proto::pagediff::PageTracker>,
    /// Surowa wartość zwrócona przez ostatnio wykonane polecenie (dla poleceń `Ret::U64`).
    last_ret: u64,
    /// Nazwa ostatnio wykonanego polecenia (do komunikatów o błędzie dekodowania następnego).
    last_name: &'static str,
    /// Opis `VkDescriptorPoolCreateInfo` po prawdziwym uchwycie puli i licznik nieudanych alokacji (diagnostyka odmów `OUT_OF_POOL_MEMORY`).
    pool_desc: HashMap<u64, String>,
    /// Pula deskryptorów (identyfikator klienta) -> zestawy z niej zarejestrowane. `vkResetDescriptorPool` i `vkDestroyDescriptorPool` zwalniają
    /// wszystkie zestawy naraz, więc muszą zdjąć je też z rejestru (inaczej po ok. milionie alokacji rejestr się zapełnia i gra pada).
    pool_sets: HashMap<u64, Vec<u64>>,
    failed_allocs: u32,
    /// Bufor na kopię odczytywanej pamięci (patrz `stage`), używany wielokrotnie.
    scratch: Vec<u8>,
    /// Odczyt pamięci przez kopię GPU (patrz `copy`).
    copy: copy::GpuCopy,
    /// Trwała pamięć podręczna potoków (`GPU_RENDERD_PIPELINE_CACHE=1`): (urządzenie, pamięć podręczna, ostatni zapis) i dane początkowe podane sterownikowi.
    pcache: Option<(u64, u64, std::time::Instant)>,
    pcache_blob: Vec<u8>,
}

// SAFETY: wskaźniki to uchwyty i adresy odwzorowań sterownika używane wyłącznie przez wątek sesji.
unsafe impl Send for Replayer {}

/// `GPU_RENDERD_TRACE=<plik>`: dopisuje nazwę każdego polecenia tuż PRZED wykonaniem w sterowniku, więc po awarii sterownika
/// ostatnia linia wskazuje sprawcę (diagnostyka; wolne, tylko do debugowania).
fn trace_path() -> Option<&'static String> {
    static PATH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| std::env::var("GPU_RENDERD_TRACE").ok()).as_ref()
}

/// Czy ślad jest włączony (odczyt zmiennej raz): sprawdzany przy KAŻDYM poleceniu, więc nie może wołać `getenv` ani budować tekstu.
fn trace_on() -> bool {
    trace_path().is_some()
}

fn trace_command(name: &str) {
    if let Some(path) = trace_path() {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{name}");
        }
    }
}

fn trace_text(line: &str) {
    if let Some(path) = trace_path() {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Do tylu bajtów (łącznie) odczytywane zakresy kopiujemy strumieniowo do zwykłej pamięci i dopiero z niej liczymy skróty:
/// odczyty pamięci write-combined albo przez PCIe są tam o rząd wielkości wolniejsze (patrz `stream`). Większe odczyty idą bez kopii
/// (to pamięci HOST_CACHED, które klient odświeża także, gdy są duże).
const STAGE_MAX_BYTES: usize = 32 << 20;

/// Skąd czytać dane do porównania: z pamięci odwzorowanej albo z kopii w `scratch`.
enum Staged {
    Mapped(*const u8, usize),
    Scratch(usize),
}

impl Staged {
    fn get<'a>(&self, scratch: &'a [u8]) -> &'a [u8] {
        match *self {
            // SAFETY: wskaźnik i długość pochodzą z odwzorowania, które żyje do końca wywołania (patrz `stage`).
            Staged::Mapped(p, n) => unsafe { std::slice::from_raw_parts(p, n) },
            Staged::Scratch(n) => &scratch[..n],
        }
    }
}

/// Przygotowuje dane do porównania obszaru `ptr[..size]`: czytane są tylko `spans` (przedziały bajtów).
///
/// # Safety
/// `ptr` musi wskazywać na odwzorowanie o długości `size`, ważne do końca użycia wyniku.
unsafe fn stage(ptr: *const u8, size: usize, spans: &[(usize, usize)], mut scratch: Vec<u8>) -> (Staged, Vec<u8>) {
    let total: usize = spans.iter().map(|(a, b)| b - a).sum();
    if total == 0 || total > STAGE_MAX_BYTES {
        return (Staged::Mapped(ptr, size), scratch);
    }
    if scratch.len() < size {
        scratch.resize(size, 0);
    }
    for &(a, b) in spans {
        crate::vk::stream::stream_copy(scratch.as_mut_ptr().add(a), ptr.add(a), b - a);
    }
    (Staged::Scratch(size), scratch)
}

fn code(e: CodecError) -> i32 {
    eprintln!("replay: {e:?}");
    ERR_UNKNOWN
}

impl Replayer {
    pub fn new(lib: Arc<LibVulkan>) -> Replayer {
        Replayer { lib, registry: Registry::new(), instance: std::ptr::null_mut(), fns: HashMap::new(), maps: HashMap::new(), read_view: None, mirror: HashMap::new(), pages: HashMap::new(), last_ret: 0, last_name: "", pool_desc: HashMap::new(), pool_sets: HashMap::new(), failed_allocs: 0, scratch: Vec::new(), copy: Default::default(), pcache: None, pcache_blob: Vec::new() }
    }



    /// Własna pamięć podręczna potoków serwera dla urządzenia `dev` (gra nie tworzy własnej: vkd3d-proton podaje VK_NULL_HANDLE), wczytana z dysku.
    fn ensure_pcache(&mut self, dev: u64) -> u64 {
        if let Some((d, c, _)) = self.pcache {
            if d == dev {
                return c;
            }
        }
        let Ok(f) = self.func_by_name("vkCreatePipelineCache") else { return 0 };
        let blob = {
            let _g = PCACHE_IO.lock().unwrap_or_else(|e| e.into_inner());
            std::fs::read(pcache_file()).ok().filter(|b| !b.is_empty() && b.len() < (1 << 30)).unwrap_or_default()
        };
        self.pcache_blob = blob;
        // VkPipelineCacheCreateInfo: sType=17 @0, pNext @8, flags @16, initialDataSize @24, pInitialData @32 (40 B).
        let mut info = [0u64; 5];
        info[0] = 17;
        info[3] = self.pcache_blob.len() as u64;
        info[4] = if self.pcache_blob.is_empty() { 0 } else { self.pcache_blob.as_ptr() as u64 };
        let mut handle: u64 = 0;
        // SAFETY: `f` to vkCreatePipelineCache(device, pCreateInfo, pAllocator, pPipelineCache); struktura i uchwyt żyją przez czas wywołania.
        let r = unsafe { call_thunk(f, &[dev, info.as_ptr() as u64, 0, &mut handle as *mut u64 as u64], &[]) };
        if r.map(|r| r as u32 as i32) != Some(0) || handle == 0 {
            return 0;
        }
        eprintln!("gpu-renderd: pamięć podręczna potoków serwera utworzona (z dysku {} B)", self.pcache_blob.len());
        self.pcache = Some((dev, handle, std::time::Instant::now()));
        handle
    }

    /// Zapisuje dane pamięci podręcznej potoków do pliku (zapis atomowy; plik wspólny dla wszystkich gier, sterownik sam odrzuca dane innej wersji).
    fn save_pcache(&mut self) {
        let Some((dev, cache, _)) = self.pcache else { return };
        let Ok(f) = self.func_by_name("vkGetPipelineCacheData") else { return };
        let mut size: usize = 0;
        // SAFETY: `f` to vkGetPipelineCacheData; parametry (urządzenie, cache, wskaźnik rozmiaru, bufor) zgodne z deklaracją.
        let ok = unsafe { call_thunk(f, &[dev, cache, &mut size as *mut usize as u64, 0], &[]) };
        if ok.map(|r| r as u32 as i32) != Some(0) || size == 0 || size > (1 << 30) {
            return;
        }
        let mut buf = vec![0u8; size];
        // SAFETY: bufor ma `size` bajtów.
        let ok = unsafe { call_thunk(f, &[dev, cache, &mut size as *mut usize as u64, buf.as_mut_ptr() as u64], &[]) };
        if ok.map(|r| r as u32 as i32).is_none_or(|r| r < 0) {
            return;
        }
        buf.truncate(size);
        eprintln!("gpu-renderd: zapis pamięci podręcznej potoków: {size} B");
        let _g = PCACHE_IO.lock().unwrap_or_else(|e| e.into_inner());
        let path = pcache_file();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, &buf).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
        if let Some(c) = self.pcache.as_mut() {
            c.2 = std::time::Instant::now();
        }
    }

    pub fn registered_handles(&self) -> usize {
        self.registry.len()
    }

    pub fn set_instance(&mut self, raw: VkInstance) {
        self.instance = raw;
        self.fns.clear();
    }

    fn func(&mut self, op: u16, name: &str) -> Result<*const c_void, i32> {
        if let Some(f) = self.fns.get(&op) {
            return Ok(*f);
        }
        if self.instance.is_null() {
            return Err(ERR_UNKNOWN);
        }
        let c = CString::new(name).map_err(|_| ERR_UNKNOWN)?;
        // SAFETY: instancja jest ważna (ustawiona przez backend po udanym `vkCreateInstance`).
        let f = unsafe { self.lib.proc_addr(self.instance, &c) }.ok_or(ERR_UNKNOWN)?;
        self.fns.insert(op, f);
        Ok(f)
    }

    fn func_by_name(&mut self, name: &str) -> Result<*const c_void, i32> {
        let (op, _) = find_command(name).ok_or(ERR_UNKNOWN)?;
        self.func(op, name)
    }

    /// Wykonuje partię poleceń; przerywa na pierwszym błędzie.
    pub fn execute(&mut self, batch: &[u8]) -> Result<(), i32> {
        let mut dec = Decoder::new(batch);
        let mut local = CmdTimes::default();
        let result = loop {
            let t0 = tick();
            let rec = Recording { reg: &self.registry, seen: RefCell::new(Vec::new()) };
            let at = batch.len() - dec.remaining();
            let dc = match decode_command(&mut dec, &rec) {
                Ok(Some(dc)) => dc,
                Ok(None) => break Ok(()),
                Err(e) => {
                    eprintln!("replay: błąd dekodowania polecenia {} (następnego po {}): {e:?}", peek_name(&batch[at..]), self.last_name);
                    break Err(code(e));
                }
            };
            let seen = rec.seen.into_inner();
            local.decode_ns += ns_since(t0);
            let t1 = tick();
            let r = self.run(&dc, &seen, false);
            if r.is_ok() && stats_on() && dc.command.name.starts_with("vkQueueSubmit2") {
                self.note_submit(&dc, &seen);
            }
            if t1.is_some() {
                let e = local.by_name.entry(dc.command.name).or_insert((0, 0));
                e.0 += 1;
                e.1 += ns_since(t1);
            }
            if let Err(c) = r {
                break Err(c);
            }
        };
        CMD_TIMES.lock().unwrap_or_else(|e| e.into_inner()).merge(local);
        result
    }

    /// Pomiar opóźnienia ukończenia: zapisuje (urządzenie, semafor, wartość) z sygnałów `VkSubmitInfo2` do listy odpytywanej przez `renderd-sublat`.
    fn note_submit(&mut self, dc: &DecodedCommand, seen: &[u64]) {
        let Ok(f) = self.func_by_name("vkGetSemaphoreCounterValue") else {
            eprintln!("renderd-sublat: brak vkGetSemaphoreCounterValue");
            return;
        };
        let Some(dev) = seen.first().and_then(|id| self.registry.get(*id)).map(|q| q.parent).filter(|d| *d != 0) else {
            // `parent` w rejestrze to już RZECZYWISTY uchwyt nadrzędny (pierwszy parametr polecenia po dekodowaniu), nie identyfikator klienta.
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("renderd-sublat: nie znaleziono urządzenia kolejki (seen {:?})", seen.iter().take(4).map(|id| self.registry.get(*id).map(|e| (e.kind, e.parent))).collect::<Vec<_>>()));
            return;
        };
        SUBMIT_DBG[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let args = dc.args.ptr as *const u8;
        // SAFETY: sloty parametrów (queue, submitCount, pSubmits, fence) po 8 B w arenie dekodera; pSubmits to tablica VkSubmitInfo2 (64 B) z zagnieżdżonymi
        // wskaźnikami w tej samej arenie; VkSemaphoreSubmitInfo (48 B): semaphore @16, value @24.
        unsafe {
            let (count, subs) = (std::ptr::read_unaligned(args.add(8) as *const u64).min(64) as usize, std::ptr::read_unaligned(args.add(16) as *const u64) as *const u8);
            if subs.is_null() {
                return;
            }
            let now = std::time::Instant::now();
            let mut g = PENDING.lock().unwrap_or_else(|e| e.into_inner());
            for i in 0..count {
                let sub = subs.add(i * 64);
                let (n, ps) = (std::ptr::read_unaligned(sub.add(48) as *const u32).min(16) as usize, std::ptr::read_unaligned(sub.add(56) as *const u64) as *const u8);
                if ps.is_null() {
                    continue;
                }
                for j in 0..n {
                    let info = ps.add(j * 48);
                    let (sem, val) = (std::ptr::read_unaligned(info.add(16) as *const u64), std::ptr::read_unaligned(info.add(24) as *const u64));
                    if g.len() < 4096 {
                        g.push(Pending { dev, sem, val, t: now, f: f as usize });
                        SUBMIT_DBG[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
        }
        start_poller();
    }

    /// Wykonuje jedno polecenie. Odpowiedź: kod wyniku (`i32` LE, także ujemny i dodatni jak `VK_NOT_READY`),
    /// potem zakodowane parametry wyjściowe. Ujemny kod nie rejestruje uchwytów i nie koduje wyników.
    pub fn query(&mut self, data: &[u8]) -> Result<Vec<u8>, i32> {
        let mut dec = Decoder::new(data);
        let rec = Recording { reg: &self.registry, seen: RefCell::new(Vec::new()) };
        let dc = match decode_command(&mut dec, &rec) {
            Ok(Some(dc)) => dc,
            Ok(None) => return Err(ERR_UNKNOWN),
            Err(e) => {
                eprintln!("replay: błąd dekodowania zapytania {} (poprzednie polecenie {}): {e:?}", peek_name(data), self.last_name);
                return Err(code(e));
            }
        };
        let seen = rec.seen.into_inner();
        if dec.remaining() != 0 {
            return Err(ERR_UNKNOWN);
        }
        let result = self.run(&dc, &seen, true)?;
        let mut enc = Encoder::new();
        enc.put_u32(result as u32);
        if result >= 0 {
            // SAFETY: `dc.args` to świeżo odtworzone i wykonane parametry tego polecenia.
            unsafe { encode_out_params(dc.command, dc.args.ptr, &mut enc, &Identity) }.map_err(code)?;
            if dc.command.ret == Ret::U64 {
                enc.put_u64(self.last_ret);
            }
        }
        Ok(enc.finish())
    }

    /// Zwraca kod wyniku polecenia (0 dla `void`). `tolerate`: ujemny kod jest wynikiem, a nie błędem partii.
    fn run(&mut self, dc: &DecodedCommand, seen: &[u64], tolerate: bool) -> Result<i32, i32> {
        let cmd = dc.command;
        let args = dc.args.ptr as *const u8;
        let f = self.func(dc.opcode, cmd.name)?;
        let (mut ints, mut floats) = (Vec::new(), Vec::new());
        for p in cmd.params() {
            // SAFETY: sloty parametrów mają 8 B i leżą w arenie o rozmiarze 8 * liczba parametrów.
            let slot = unsafe { std::ptr::read_unaligned(args.add(p.offset as usize) as *const u64) };
            match (p.shape, p.elem, p.type_name) {
                (Shape::Value, Elem::Scalar, "float") => floats.push(f64::from_bits(slot & 0xFFFF_FFFF)),
                (Shape::Value, Elem::Scalar, "double") => floats.push(f64::from_bits(slot)),
                _ => ints.push(slot),
            }
        }
        let parent = cmd
            .params()
            .first()
            .filter(|p| p.shape == Shape::Value && p.elem == Elem::Handle)
            .map(|p| ints.first().copied().filter(|_| p.offset == 0).unwrap_or(0))
            .unwrap_or(0);
        // SAFETY: `args` wskazuje na sloty tego polecenia; wskaźniki w nich pochodzą z areny dekodera.
        let outs = unsafe { out_handles(cmd, args) }.map_err(code)?;
        let ids: Vec<Vec<u64>> = outs.iter().map(|(_, p, n)| (0..*n).map(|i| unsafe { std::ptr::read_unaligned(p.add(i)) }).collect()).collect();
        let size = if cmd.name == "vkAllocateMemory" { unsafe { arg_uint(cmd, args, "pAllocateInfo->allocationSize") }.unwrap_or(0) } else { 0 };
        self.last_name = cmd.name;
        trace_command(cmd.name);
        // Rozmiary rysowań i dispatchy w śladzie: zawieszenie GPU (pętla albo gigantyczny dispatch z nieaktualnych danych) widać po absurdalnych liczbach.
        if matches!(cmd.name, "vkCmdDispatch" | "vkCmdDraw" | "vkCmdDrawIndexed" | "vkCmdDispatchIndirect" | "vkCmdDrawIndirect" | "vkCmdDrawIndexedIndirect" | "vkCmdDispatchBase") && trace_on() {
            trace_text(&format!("  args {} {:?}", cmd.name, &ints[1.min(ints.len())..ints.len().min(8)]));
        }
        if trace_on() && (cmd.name == "vkCreateDescriptorPool" || cmd.name == "vkAllocateDescriptorSets") {
            // SAFETY: parametr 1 to wskaźnik na zdekodowaną strukturę w arenie.
            unsafe {
                let ptr = std::ptr::read_unaligned(args.add(8) as *const u64) as *const u8;
                let d = if cmd.name == "vkCreateDescriptorPool" { gpu_proto::debug::describe_descriptor_pool_info(ptr) } else { gpu_proto::debug::describe_descriptor_set_alloc(ptr) };
                trace_text(&format!("  {} {d}", cmd.name));
            }
        }
        if cmd.name == "vkCreateGraphicsPipelines" && trace_on() {
            // SAFETY: sloty parametrów (8 B każdy) leżą w arenie; parametr 3 to pCreateInfos, 2 to createInfoCount.
            unsafe {
                let slot = |i: usize| std::ptr::read_unaligned(args.add(i * 8) as *const u64);
                for i in 0..slot(2).min(8) as usize {
                    trace_text(&format!("  pipeline[{i}] server: {}", gpu_proto::debug::describe_graphics_pipeline_info((slot(3) as *const u8).add(i * 144))));
                }
            }
        }
        // Obiekty używane przez zapytania na kanale odczytów (`QueryAfter`) zdejmujemy z jego tabeli PRZED zniszczeniem: blokada zapisu czeka na zapytania w toku, więc wątek
        // odczytu nie użyje widoku, samplera ani urządzenia po `vkDestroy*` (wcześniej wpis znikał dopiero po wywołaniu, co dało use-after-free i VK_ERROR_DEVICE_LOST).
        if matches!(cmd.name, "vkDestroyImageView" | "vkDestroySampler" | "vkDestroyDevice") {
            if let (Some(v), Some(id)) = (&self.read_view, seen.get(if cmd.name == "vkDestroyDevice" { 0 } else { 1 })) {
                v.desc_remove(*id);
            }
        }
        // Obiekty pomocnicze kopii GPU zwalniamy przed obiektami, na których wiszą (inaczej zostaną w sterowniku).
        if cmd.name == "vkDestroyDevice" {
            self.copy_forget_device(ints[0]);
        } else if cmd.name == "vkFreeMemory" && ints.len() >= 2 {
            self.copy_forget_memory(ints[0], ints[1]);
        }
        // SAFETY: `f` to funkcja Vulkana o nazwie polecenia, a parametry odpowiadają jego deklaracji (metadane z vk.xml).
        let t0 = trace_on().then(std::time::Instant::now);
        let mut ints = ints;
        if pcache_enabled() && matches!(cmd.name, "vkCreateGraphicsPipelines" | "vkCreateComputePipelines") && ints.len() >= 2 && ints[1] == 0 {
            let c = self.ensure_pcache(ints[0]);
            if c != 0 {
                ints[1] = c;
            }
        }
        if pcache_enabled() {
            if cmd.name == "vkCreatePipelineCache" && ints.len() >= 4 && ints[1] != 0 {
                // VkPipelineCacheCreateInfo: flags @16, initialDataSize @24, pInitialData @32. Gra zaczyna z pustym cache: podajemy dane z dysku.
                let info = ints[1] as *mut u8;
                // SAFETY: parametr 1 to zdekodowana struktura w arenie (48 B).
                unsafe {
                    if std::ptr::read_unaligned(info.add(24) as *const usize) == 0 {
                        let _g = PCACHE_IO.lock().unwrap_or_else(|e| e.into_inner());
                        if let Ok(b) = std::fs::read(pcache_file()) {
                            if !b.is_empty() && b.len() < (1 << 30) {
                                self.pcache_blob = b;
                                std::ptr::write_unaligned(info.add(24) as *mut usize, self.pcache_blob.len());
                                std::ptr::write_unaligned(info.add(32) as *mut u64, self.pcache_blob.as_ptr() as u64);
                            }
                        }
                    }
                }
            } else if cmd.name == "vkDestroyDevice" && self.pcache.is_some_and(|c| c.0 == ints[0]) {
                // Przed zniszczeniem urządzenia zapisujemy dane i porzucamy własną pamięć podręczną (jej uchwyt przestaje być ważny razem z urządzeniem).
                self.save_pcache();
                self.pcache = None;
            } else if cmd.name == "vkDestroyPipelineCache" && ints.len() >= 2 && self.pcache.is_some_and(|c| c.1 == ints[1]) {
                self.save_pcache();
                self.pcache = None;
            }
        }
        let lifecycle = matches!(cmd.name, "vkCreateDevice" | "vkDestroyDevice");
        let mut life_guard = lifecycle.then(|| lifecycle_lock(cmd.name == "vkCreateDevice")).flatten();
        let rax = unsafe { call_thunk(f, &ints, &floats) };
        if let Some(g) = life_guard.as_mut() {
            **g = Some(std::time::Instant::now());
        }
        drop(life_guard);
        let rax = rax.ok_or(ERR_UNKNOWN)?;
        if let Some(t0) = t0 {
            trace_text(&format!("  t {} {}us", cmd.name, t0.elapsed().as_micros()));
        }
        if cmd.name == "vkCreateDescriptorPool" && trace_on() {
            // SAFETY: parametr 3 to wskaźnik wyjściowy na uchwyt puli (sterownik właśnie go wpisał).
            let pool = unsafe { std::ptr::read_unaligned(std::ptr::read_unaligned(args.add(24) as *const u64) as *const u64) };
            trace_text(&format!("  pool utworzona: {pool:#x}"));
        }
        self.last_ret = rax;
        let result = if cmd.ret == Ret::VkResult { rax as u32 as i32 } else { 0 };
        if pcache_enabled() && result >= 0 {
            if cmd.name == "vkCreatePipelineCache" && ints.len() >= 4 && ints[3] != 0 {
                // SAFETY: parametr 3 to wskaźnik wyjściowy na uchwyt, który sterownik właśnie wpisał.
                let real = unsafe { std::ptr::read_unaligned(ints[3] as *const u64) };
                if real != 0 {
                    eprintln!("gpu-renderd: pamięć podręczna potoków utworzona (dane początkowe z dysku: {} B)", self.pcache_blob.len());
                    self.pcache = Some((ints[0], real, std::time::Instant::now()));
                }
            } else if matches!(cmd.name, "vkCreateGraphicsPipelines" | "vkCreateComputePipelines") && self.pcache.is_some_and(|c| c.2.elapsed().as_secs() >= 60) {
                self.save_pcache();
            }
        }
        if result >= 0 && cmd.name == "vkCreateDescriptorPool" {
            // SAFETY: parametr 1 to zdekodowana struktura w arenie, parametr 3 wskaźnik na uchwyt, który sterownik właśnie wpisał.
            unsafe {
                let info = std::ptr::read_unaligned(args.add(8) as *const u64) as *const u8;
                let pool = std::ptr::read_unaligned(std::ptr::read_unaligned(args.add(24) as *const u64) as *const u64);
                self.pool_desc.insert(pool, gpu_proto::debug::describe_descriptor_pool_info(info));
            }
        }
        if result < 0 && cmd.name == "vkAllocateDescriptorSets" && self.failed_allocs < 20 {
            self.failed_allocs += 1;
            // SAFETY: parametr 1 to zdekodowane `VkDescriptorSetAllocateInfo` (pula @16 jako prawdziwy uchwyt).
            unsafe {
                let info = std::ptr::read_unaligned(args.add(8) as *const u64) as *const u8;
                let pool = std::ptr::read_unaligned(info.add(16) as *const u64);
                eprintln!("replay: odmowa alokacji {result}: {} ; pula: {}", gpu_proto::debug::describe_descriptor_set_alloc(info), self.pool_desc.get(&pool).map_or("(nieznana)", |s| s.as_str()));
            }
        }
        if result == -4 {
            device_lost_exit(cmd.name);
        }
        if result < 0 {
            eprintln!("replay: {} zwróciło {result}", cmd.name);
            return if tolerate { Ok(result) } else { Err(result) };
        }
        if cmd.name == "vkGetDeviceQueue" && ints.len() >= 4 {
            // SAFETY: parametr 3 to wskaźnik wyjściowy na uchwyt kolejki (sterownik właśnie go wpisał).
            let q = unsafe { std::ptr::read_unaligned(ints[3] as *const u64) };
            self.copy.queues.entry(ints[0]).or_insert((q, ints[1] as u32));
        }
        if cmd.name == "vkAllocateMemory" {
            // SAFETY: `args` to sloty tego polecenia; `pAllocateInfo->memoryTypeIndex` czytamy z zdekodowanej struktury.
            if let (Some(t), Some(id)) = (unsafe { arg_uint(cmd, args, "pAllocateInfo->memoryTypeIndex") }, ids.first().and_then(|v| v.first())) {
                self.copy.mem_types.insert(*id, t as u32);
            }
        }
        let set_ids: Vec<u64> = if cmd.name == "vkAllocateDescriptorSets" { ids.first().cloned().unwrap_or_default() } else { Vec::new() };
        for ((kind, p, _), ids) in outs.iter().zip(ids) {
            for (i, id) in ids.iter().enumerate() {
                // SAFETY: sterownik wpisał prawdziwy uchwyt w miejsce identyfikatora klienta.
                let real = unsafe { std::ptr::read_unaligned(p.add(i)) };
                // Sterownik zostawia VK_NULL_HANDLE, gdy np. potok wymaga kompilacji (VK_PIPELINE_COMPILE_REQUIRED): takiego
                // uchwytu nie rejestrujemy, więc późniejsze użycie jest błędem, a nie wywołaniem sterownika z null.
                if real == 0 {
                    continue;
                }
                self.registry.register(*id, Entry { kind, real, parent, size }).map_err(code)?;
                if let Some(v) = self.read_view.clone() {
                    v.desc_insert(kind, *id, real);
                    if *kind == "VkDevice" {
                        if let Ok(f) = self.func_by_name("vkGetDescriptorEXT") {
                            v.set_desc_fn(f);
                        }
                    }
                }
            }
        }
        if cmd.name == "vkAllocateDescriptorSets" && seen.len() >= 2 {
            // seen: [urządzenie, pula, układy...]; zestawy z tej alokacji należą do puli seen[1].
            self.pool_sets.entry(seen[1]).or_default().extend(set_ids);
        }
        self.unregister_after(cmd, seen);
        Ok(result)
    }

    /// `vkDestroy*` i `vkFree*` zdejmują obiekt z rejestru (identyfikatory z sieci, nie prawdziwe uchwyty).
    fn unregister_after(&mut self, cmd: &CommandMeta, seen: &[u64]) {
        let n = cmd.name;
        if (n == "vkResetDescriptorPool" || n == "vkDestroyDescriptorPool") && seen.len() >= 2 {
            for id in self.pool_sets.remove(&seen[1]).unwrap_or_default() {
                self.registry.unregister(id);
            }
        }
        let ids: &[u64] = if n == "vkFreeCommandBuffers" || n == "vkFreeDescriptorSets" {
            seen.get(2..).unwrap_or(&[])
        } else if n == "vkDestroyDevice" || n == "vkDestroyInstance" {
            // Niszczony obiekt jest parametrem 0 (nie ma obiektu nadrzędnego).
            seen.get(..1).unwrap_or(&[])
        } else if n.starts_with("vkDestroy") || n == "vkFreeMemory" {
            seen.get(1..2).unwrap_or(&[])
        } else {
            &[]
        };
        for id in ids {
            self.registry.unregister(*id);
            if let Some(v) = &self.read_view {
                v.remove(*id);
                v.desc_remove(*id);
            }
            self.maps.remove(id);
            self.mirror.remove(id);
            self.pages.remove(id);
            self.copy.mem_types.remove(id);
        }
    }

    fn mapping(&mut self, memory: u64) -> Result<(*mut u8, Entry, u64), i32> {
        let e = *self.registry.get(memory).filter(|e| e.kind == "VkDeviceMemory").ok_or(ERR_UNKNOWN)?;
        if let Some(p) = self.maps.get(&memory) {
            return Ok((*p, e, e.parent));
        }
        let f = self.func_by_name("vkMapMemory")?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        // SAFETY: vkMapMemory(device, memory, offset, size, flags, ppData): wszystkie wskaźniki żywe, uchwyty z rejestru.
        let r = unsafe { call_thunk(f, &[e.parent, e.real, 0, VK_WHOLE_SIZE, 0, &mut ptr as *mut *mut u8 as u64], &[]) }.ok_or(ERR_UNKNOWN)?;
        if (r as u32 as i32) < 0 || ptr.is_null() {
            return Err(r as u32 as i32);
        }
        self.maps.insert(memory, ptr);
        if let Some(v) = self.read_view.clone() {
            if let Ok(inv) = self.func_by_name("vkInvalidateMappedMemoryRanges") {
                v.set_invalidate(inv);
            }
            v.insert(memory, crate::readview::MapInfo { ptr: ptr as usize, size: e.size, device: e.parent, memory: e.real });
        }
        Ok((ptr, e, e.parent))
    }

    fn range_call(&mut self, name: &str, device: u64, memory_real: u64) -> Result<(), i32> {
        let f = self.func_by_name(name)?;
        let mut r = [0u64; 5];
        r[0] = ST_MAPPED_MEMORY_RANGE as u64;
        r[2] = memory_real;
        r[4] = VK_WHOLE_SIZE;
        // SAFETY: VkMappedMemoryRange (40 B) zbudowany na stosie, ważny przez czas wywołania.
        let res = unsafe { call_thunk(f, &[device, 1, r.as_ptr() as u64], &[]) }.ok_or(ERR_UNKNOWN)?;
        if (res as u32 as i32) < 0 {
            return Err(res as u32 as i32);
        }
        Ok(())
    }

    /// Zapisuje bajty do pamięci urządzenia (przez odwzorowanie); pamięć musi być widoczna dla hosta.
    pub fn mem_write(&mut self, memory: u64, offset: u64, data: &[u8]) -> Result<(), i32> {
        let (e, device) = self.mem_write_nofl(memory, offset, data)?;
        self.range_call("vkFlushMappedMemoryRanges", device, e.real)
    }

    /// Zapis bajtów do odwzorowanej pamięci, lustra i śledzenia stron, bez `vkFlushMappedMemoryRanges` (wołający flushuje po całej serii).
    fn mem_write_nofl(&mut self, memory: u64, offset: u64, data: &[u8]) -> Result<(Entry, u64), i32> {
        let (ptr, e, device) = self.mapping(memory)?;
        let end = offset.checked_add(data.len() as u64).ok_or(ERR_UNKNOWN)?;
        if end > e.size {
            return Err(ERR_UNKNOWN);
        }
        use std::sync::atomic::Ordering::Relaxed;
        let t0 = tick();
        // SAFETY: zakres [offset, offset+len) mieści się w odwzorowanej pamięci o rozmiarze `e.size`.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.add(offset as usize), data.len()) };
        let ns_copy = ns_since(t0);
        let t1 = tick();
        self.mirror.entry(memory).or_insert_with(|| vec![0u8; e.size as usize])[offset as usize..end as usize].copy_from_slice(data);
        let ns_mirror = ns_since(t1);
        let t2 = tick();
        // Klient ma te strony w takim stanie, jaki właśnie wysłał: odczyt różnic nie odeśle ich z powrotem.
        self.pages.entry(memory).or_insert_with(|| gpu_proto::pagediff::PageTracker::new(e.size as usize)).mark_data(offset as usize, data);
        if t2.is_some() {
            MW_NS[2].fetch_add(ns_copy, Relaxed);
            MW_NS[3].fetch_add(ns_mirror, Relaxed);
            MW_NS[4].fetch_add(ns_since(t2), Relaxed);
        }
        Ok((e, device))
    }

    /// Kilka fragmentów jednej pamięci w jednej ramce: prefiks to sklejone poprzednie treści fragmentów z lustra (przed zapisem któregokolwiek z nich),
    /// po rozpakowaniu sprawdzane są długość i crc32c; potem fragmenty trafiają do pamięci po kolei, a `vkFlushMappedMemoryRanges` jest jedno.
    pub fn mem_write_runs_pfx(&mut self, memory: u64, runs: &[(u64, u32)], raw_len: u32, raw_crc: u32, packed: bool, data: &[u8]) -> Result<(), i32> {
        let e = *self.registry.get(memory).filter(|e| e.kind == "VkDeviceMemory").ok_or(ERR_UNKNOWN)?;
        let mut total = 0u64;
        for &(o, l) in runs {
            total += l as u64;
            o.checked_add(l as u64).filter(|x| *x <= e.size).ok_or_else(|| {
                eprintln!("gpu-renderd: runs-pfx: fragment {o}+{l} poza pamięcią {memory:#x} (rozmiar {})", e.size);
                ERR_UNKNOWN
            })?;
        }
        if total != raw_len as u64 {
            eprintln!("gpu-renderd: runs-pfx: suma fragmentów {total} != raw_len {raw_len}");
            return Err(ERR_UNKNOWN);
        }
        let t_dec = tick();
        let raw: Vec<u8> = if packed {
            let mirror = self.mirror.entry(memory).or_insert_with(|| vec![0u8; e.size as usize]);
            let mut prefix: Vec<u8> = Vec::with_capacity(raw_len as usize);
            for &(o, l) in runs {
                prefix.extend_from_slice(&mirror[o as usize..o as usize + l as usize]);
            }
            let mut raw: Vec<u8> = Vec::with_capacity(raw_len as usize);
            if !zstd_pfx_decompress(&prefix, data, &mut raw) {
                eprintln!("gpu-renderd: runs-pfx: rozpakowanie nieudane (pamięć {memory:#x}, {} fragmentów, raw_len {raw_len}, data {} B)", runs.len(), data.len());
                return Err(ERR_UNKNOWN);
            }
            raw
        } else {
            data.to_vec()
        };
        MW_NS[0].fetch_add(ns_since(t_dec), std::sync::atomic::Ordering::Relaxed);
        let t_crc = tick();
        let crc_ok = gpu_proto::frame::crc32c(&raw) == raw_crc;
        MW_NS[1].fetch_add(ns_since(t_crc), std::sync::atomic::Ordering::Relaxed);
        if raw.len() != raw_len as usize || !crc_ok {
            eprintln!("gpu-renderd: runs-pfx: crc/długość (pamięć {memory:#x}, {} fragmentów, packed {packed}, raw {} z {raw_len})", runs.len(), raw.len());
            return Err(ERR_UNKNOWN);
        }
        let mut at = 0usize;
        let mut last = None;
        for &(o, l) in runs {
            last = Some(self.mem_write_nofl(memory, o, &raw[at..at + l as usize])?);
            at += l as usize;
        }
        let t_fl = tick();
        let r = match last {
            Some((e, device)) => self.range_call("vkFlushMappedMemoryRanges", device, e.real),
            None => Ok(()),
        };
        MW_NS[5].fetch_add(ns_since(t_fl), std::sync::atomic::Ordering::Relaxed);
        r
    }

    /// Zapis skompresowany z prefiksem: poprzednia treść tego zakresu z lustra jest słownikiem zstd. Wynik musi mieć dokładnie `raw_len` bajtów i zgodne
    /// crc32c (rozbieżność lustra klienta i serwera to błąd, nie cicha korupcja).
    pub fn mem_write_pfx(&mut self, memory: u64, offset: u64, raw_len: u32, raw_crc: u32, data: &[u8]) -> Result<(), i32> {
        let e = *self.registry.get(memory).filter(|e| e.kind == "VkDeviceMemory").ok_or(ERR_UNKNOWN)?;
        let end = offset.checked_add(raw_len as u64).filter(|x| *x <= e.size).ok_or(ERR_UNKNOWN)?;
        let raw = {
            let mirror = self.mirror.entry(memory).or_insert_with(|| vec![0u8; e.size as usize]);
            let prefix = &mirror[offset as usize..end as usize];
            let mut raw: Vec<u8> = Vec::with_capacity(raw_len as usize);
            // Pojemność wyjścia ogranicza rozpakowanie (bomba dekompresyjna niemożliwa).
            if !zstd_pfx_decompress(prefix, data, &mut raw) || raw.len() != raw_len as usize || gpu_proto::frame::crc32c(&raw) != raw_crc {
                return Err(ERR_UNKNOWN);
            }
            raw
        };
        self.mem_write(memory, offset, &raw)
    }

    /// Zapis kilku fragmentów jednej pamięci jednym odwzorowaniem i jednym `vkFlushMappedMemoryRanges` (patrz `Request::MemWriteRuns`).
    pub fn mem_write_runs(&mut self, memory: u64, runs: &[(u64, u32)], pages: &[(u32, u64)], raw: &[u8]) -> Result<(), i32> {
        let (ptr, e, device) = self.mapping(memory)?;
        let mut at = 0usize;
        for &(offset, len) in runs {
            let end = offset.checked_add(len as u64).filter(|x| *x <= e.size).ok_or(ERR_UNKNOWN)?;
            let next = at.checked_add(len as usize).filter(|x| *x <= raw.len()).ok_or(ERR_UNKNOWN)?;
            let part = &raw[at..next];
            // SAFETY: zakres [offset, end) mieści się w odwzorowanej pamięci o rozmiarze `e.size`.
            unsafe { std::ptr::copy_nonoverlapping(part.as_ptr(), ptr.add(offset as usize), part.len()) };
            self.pages.entry(memory).or_insert_with(|| gpu_proto::pagediff::PageTracker::new(e.size as usize)).mark_data(offset as usize, part);
            let _ = end;
            at = next;
        }
        // Strony dotknięte zapisem nie zostały przesłane w całości: ich skróty podaje klient (po zapisie), żeby odczyt różnic ich nie odsyłał.
        if let Some(t) = self.pages.get_mut(&memory) {
            for &(i, h) in pages {
                t.set_hash(i as usize, h);
            }
        }
        self.range_call("vkFlushMappedMemoryRanges", device, e.real)
    }

    /// Odczyt różnic: tylko strony, które zmieniły się od ostatniego zapisu lub odczytu tej pamięci (limit jednej odpowiedzi
    /// to `max_bytes`; flaga `more` mówi, że trzeba zapytać ponownie). Format: `pagediff::encode_segments`.
    pub fn mem_read_delta(&mut self, memory: u64, max_bytes: usize) -> Result<Vec<u8>, i32> {
        let (ptr, e, device) = self.mapping(memory)?;
        self.range_call("vkInvalidateMappedMemoryRanges", device, e.real)?;
        let size = e.size as usize;
        let spans = [(0usize, size)];
        // Cała pamięć bez cache (okno BAR) czytana procesorem to ok. 380 MB/s: kopia przez GPU (patrz `copy`).
        let gpu = if self.mem_is_host_cached(memory) { None } else { self.gpu_staged(memory, &spans) };
        // SAFETY: odwzorowanie ma `e.size` bajtów.
        let (data, scratch) = match gpu {
            Some(d) => (d, std::mem::take(&mut self.scratch)),
            None => unsafe { stage(ptr, size, &spans, std::mem::take(&mut self.scratch)) },
        };
        let tracker = self.pages.entry(memory).or_insert_with(|| gpu_proto::pagediff::PageTracker::new(size));
        let (ranges, more) = tracker.changed(data.get(&scratch), max_bytes);
        let out = gpu_proto::pagediff::encode_segments(data.get(&scratch), &ranges, more);
        self.scratch = scratch;
        Ok(out)
    }

    /// Jak `mem_read_delta`, ale tylko dla stron w `ranges`: pamięć poza nimi nie jest czytana ani haszowana.
    pub fn mem_read_delta_ranges(&mut self, memory: u64, ranges: &[(u64, u64)], max_bytes: usize, cached: bool) -> Result<Vec<u8>, i32> {
        let (ptr, e, device) = self.mapping(memory)?;
        self.range_call("vkInvalidateMappedMemoryRanges", device, e.real)?;
        let size = e.size as usize;
        let spans = gpu_proto::pagediff::page_spans(ranges, size);
        // Pamięć HOST_CACHED czyta się szybko: kopia pośrednia (potrzebna tylko dla wolnej pamięci write-combined) byłaby stratą.
        let spans_for_stage: &[(usize, usize)] = if cached { &[] } else { &spans };
        let gpu = if cached { None } else { self.gpu_staged(memory, &spans) };
        // SAFETY: odwzorowanie ma `e.size` bajtów.
        let (data, scratch) = match gpu {
            Some(d) => (d, std::mem::take(&mut self.scratch)),
            None => unsafe { stage(ptr, size, spans_for_stage, std::mem::take(&mut self.scratch)) },
        };
        let tracker = self.pages.entry(memory).or_insert_with(|| gpu_proto::pagediff::PageTracker::new(size));
        let (changed, more) = tracker.changed_in(data.get(&scratch), ranges, max_bytes);
        let out = gpu_proto::pagediff::encode_segments(data.get(&scratch), &changed, more);
        self.scratch = scratch;
        Ok(out)
    }

    /// Patrz `GpuBackend::mem_prefetch`.
    pub fn mem_prefetch(&mut self, items: &[DeltaItem]) {
        self.gpu_prefetch(items);
    }

    pub fn mem_prefetch_end(&mut self) {
        self.gpu_prefetch_end();
    }

    pub fn mem_read(&mut self, memory: u64, offset: u64, len: u32) -> Result<Vec<u8>, i32> {
        let (ptr, e, device) = self.mapping(memory)?;
        let end = offset.checked_add(len as u64).ok_or(ERR_UNKNOWN)?;
        if end > e.size {
            return Err(ERR_UNKNOWN);
        }
        self.range_call("vkInvalidateMappedMemoryRanges", device, e.real)?;
        // SAFETY: jak w `mem_write`.
        Ok(unsafe { std::slice::from_raw_parts(ptr.add(offset as usize), len as usize) }.to_vec())
    }

    /// Niszczy wszystkie urządzenia sesji (po `vkDeviceWaitIdle`); wywoływane przed zniszczeniem instancji.
        pub fn set_read_view(&mut self, view: std::sync::Arc<crate::readview::ReadView>) {
        self.read_view = Some(view);
    }

    pub fn destroy_devices(&mut self) {
        let devices: Vec<(u64, Entry)> = self.registry_devices();
        // Całe sprzątanie sesji pod blokadą cyklu życia (patrz `DEVICE_LIFECYCLE`), z zapisem czasu końca.
        let mut life_guard = (!devices.is_empty()).then(|| lifecycle_lock(false)).flatten();
        for (id, e) in devices {
            if let (Ok(wait), Ok(destroy)) = (self.func_by_name("vkDeviceWaitIdle"), self.func_by_name("vkDestroyDevice")) {
                // SAFETY: uchwyt urządzenia jest ważny do chwili zniszczenia; po nim wpis znika z rejestru.
                unsafe {
                    call_thunk(wait, &[e.real], &[]);
                    // Obiekty potomne urządzenia niszczymy sami, w kolejności zależności: gdy sesja kończy się bez ich zwolnienia (zabita gra), sterownik NVIDIA
                    // zostawiał po każdej sesji ok. 20 deskryptorów /dev/nvidia0 i 200-260 MB RSS, a po ok. 28 sesjach `vkCreateDevice` trwał od 8 do 126 s.
                    for kind in CHILD_KINDS_IN_DESTROY_ORDER {
                        let Ok(df) = self.func_by_name(&format!("vkDestroy{}", &kind[2..])) else { continue };
                        for (cid, c) in self.registry.entries_of_kind(kind) {
                            if c.parent == e.real {
                                call_thunk(df, &[e.real, c.real, 0], &[]);
                                self.registry.unregister(cid);
                            }
                        }
                    }
                    // Zestawy deskryptorów i bufory poleceń zniknęły razem z pulami: tylko wpisy rejestru.
                    for kind in ["VkDescriptorSet", "VkCommandBuffer"] {
                        for (cid, c) in self.registry.entries_of_kind(kind) {
                            if c.parent == e.real {
                                self.registry.unregister(cid);
                            }
                        }
                    }
                    // Sterownik NVIDIA nie zwalnia pamięci urządzenia przy `vkDestroyDevice`, gdy sesja kończy się bez zwolnienia obiektów (zerwane
                    // połączenie, zabita gra): po jednym przebiegu GravityMarka zostawało 2 GB VRAM, po awarii Cyberpunka 15 GB. Zwalniamy więc
                    // wszystkie alokacje tego urządzenia sami (po `vkDeviceWaitIdle` nic z nich nie korzysta).
                    if let (Ok(unmap), Ok(free)) = (self.func_by_name("vkUnmapMemory"), self.func_by_name("vkFreeMemory")) {
                        for (mid, m) in self.registry.entries_of_kind("VkDeviceMemory") {
                            if m.parent != e.real {
                                continue;
                            }
                            if let Some(v) = &self.read_view {
                                v.remove(mid);
                            }
                            if self.maps.remove(&mid).is_some() {
                                call_thunk(unmap, &[e.real, m.real], &[]);
                            }
                            call_thunk(free, &[e.real, m.real, 0], &[]);
                            self.mirror.remove(&mid);
                            self.registry.unregister(mid);
                        }
                    }
                    call_thunk(destroy, &[e.real, 0], &[]);
                }
            }
            self.registry.unregister(id);
        }
        if let Some(g) = life_guard.as_mut() {
            **g = Some(std::time::Instant::now());
        }
        drop(life_guard);
        if let Some(v) = &self.read_view {
            v.clear();
        }
        self.maps.clear();
        self.mirror.clear();
    }

    fn registry_devices(&self) -> Vec<(u64, Entry)> {
        self.registry.entries_of_kind("VkDevice")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn sum8(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64, g: u64, h: u64) -> u64 {
        a + 2 * b + 3 * c + 4 * d + 5 * e + 6 * f + 7 * g + 8 * h
    }

    unsafe extern "C" fn mixed(a: u64, x: f32, b: u64, y: f64, c: u64) -> u64 {
        (a + b + c) * 1000 + (x * 10.0) as u64 + (y * 100.0) as u64
    }

    unsafe extern "C" fn ret32(_a: u64) -> i32 {
        -7
    }

    #[test]
    fn thunk_passes_more_than_six_integer_arguments_in_order() {
        let r = unsafe { call_thunk(sum8 as *const () as *const c_void, &[1, 2, 3, 4, 5, 6, 7, 8], &[]) }.unwrap();
        assert_eq!(r, 1 + 4 + 9 + 16 + 25 + 36 + 49 + 64);
    }

    #[test]
    fn thunk_routes_floats_to_xmm_registers_independently_of_integers() {
        let x = f64::from_bits(2.5f32.to_bits() as u64); // float w dolnych 32 bitach xmm
        let r = unsafe { call_thunk(mixed as *const () as *const c_void, &[1, 2, 3], &[x, 1.5]) }.unwrap();
        assert_eq!(r, 6000 + 25 + 150);
    }

    #[test]
    fn thunk_returns_the_low_32_bits_for_vkresult_style_functions() {
        let r = unsafe { call_thunk(ret32 as *const () as *const c_void, &[0], &[]) }.unwrap();
        assert_eq!(r as u32 as i32, -7);
    }

    #[test]
    fn too_many_arguments_are_refused_not_truncated() {
        assert!(unsafe { call_thunk(sum8 as *const () as *const c_void, &[0; 15], &[]) }.is_none());
        assert!(unsafe { call_thunk(sum8 as *const () as *const c_void, &[0], &[0.0; 9]) }.is_none());
    }
}
