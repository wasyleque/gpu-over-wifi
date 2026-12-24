//! Generyczne przekazywanie poleceń Vulkana do serwera.
//!
//! `entry::<OP>` to odwrotność thunka serwera: jeden odbiornik czyta argumenty całkowite z rejestrów i stosu oraz
//! `float`/`double` z `xmm` (System V x86_64), więc obsługuje dowolne polecenie bez ręcznej sygnatury. Dalej:
//! parametry trafiają do 8-bajtowych slotów, kodek zamienia je na bajty, a klasa polecenia (z `vk.xml`) wybiera
//! drogę: partia bez czekania (większość) albo synchroniczne zapytanie (polecenia z wynikiem lub oczekiwaniem).

use std::collections::HashMap;

use gpu_proto::meta::{CmdClass, Elem, Ret, Shape, COMMANDS};
use gpu_proto::msg::{Request, Response, MAX_BATCH};
use gpu_vkcodec::codec::{decode_out_params, encode_command, out_handles, Ctx};
use gpu_vkcodec::CodecError;
use gpu_wire::{Decoder, Encoder};

use super::{lock, InstState, InstanceObj, CURRENT};

pub type Entry = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, f64, f64, f64, f64, f64, f64, f64, f64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;

const VK_ERROR_INITIALIZATION_FAILED: i32 = -3;
const VK_ERROR_MEMORY_MAP_FAILED: i32 = -5;
const VK_ERROR_DEVICE_LOST: i32 = -4;
/// Partia wychodzi, gdy przekroczy ten rozmiar (albo na punkcie synchronizacji).
/// Opcje domyślnie WŁĄCZONE (`=0` wyłącza). Pomiar 2026-11-21 na Cyberpunku: bez `GPU_ICD_SEM_CACHE` albo bez `GPU_ICD_LAZY_SCAN_ONE` 23,0 FPS wobec 32,5 z nimi (-30%),
/// a były opcjami wyłączonymi domyślnie i ustawiał je tylko plik konfiguracji tej jednej gry; gra bez tych zmiennych (np. Rise of the Tomb Raider) traciła jedną trzecią.
fn on_by_default(name: &str) -> bool {
    std::env::var(name).map(|v| v != "0").unwrap_or(true)
}

const BATCH_FLUSH_DEFAULT: usize = 64 * 1024;

/// Próg wysłania zaległej partii poleceń (`GPU_ICD_BATCH_FLUSH_KB`, domyślnie 64): mniejszy próg pozwala serwerowi zacząć odtwarzanie wcześniej, gdy klient
/// jeszcze nagrywa (nakładanie nagrywania i wykonania), kosztem większej liczby pakietów.
fn batch_flush() -> usize {
    static V: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("GPU_ICD_BATCH_FLUSH_KB").ok().and_then(|v| v.parse::<usize>().ok()).filter(|k| (1..=1024).contains(k)).map_or(BATCH_FLUSH_DEFAULT, |k| k * 1024))
}
/// Największy deskryptor, który zapamiętujemy (sterowniki zwracają kilkadziesiąt bajtów) i limit liczby wpisów cache.
const DESC_CACHE_MAX_BYTES: u64 = 1024;
const DESC_CACHE_MAX_ENTRIES: usize = 200_000;
const MEM_CHUNK: usize = 4 * 1024 * 1024;

/// Rozmiar kawałka zapisu pamięci (kompresja jednego zadania): domyślnie `MEM_CHUNK`; `GPU_ICD_WRITE_CHUNK_KB` (64..4096) skraca najdłuższe nieprzerywalne zadanie kompresji,
/// za którym czeka w kolejce wysyłki każde zapytanie (średnio 1,9 ms w Cyberpunku).
fn write_chunk() -> usize {
    static V: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("GPU_ICD_WRITE_CHUNK_KB").ok().and_then(|v| v.parse::<usize>().ok()).filter(|k| (64..=4096).contains(k)).map_or(MEM_CHUNK, |k| k * 1024))
}
const DISPATCHABLE: &[&str] = &["VkInstance", "VkPhysicalDevice", "VkDevice", "VkQueue", "VkCommandBuffer"];

/// Obiekt dyspozycyjny ICD (urządzenie, kolejka, bufor poleceń): wskaźnik loadera i identyfikator protokołu.
#[repr(C)]
pub struct DispObj {
    loader_data: usize,
    id: u64,
    /// Instancja (`InstanceObj`), która wydała ten obiekt; 0 = nieznana (wtedy bieżąca).
    inst: usize,
    /// Dla bufora poleceń: zakodowane `vkCmd*` jeszcze niewysłane do wspólnej partii (szybka ścieżka, patrz `fast_record`). Bufor jest
    /// PER BUFOR POLECEŃ, a nie per wątek: vkd3d-proton nagrywa jeden bufor na kilku wątkach, a polecenia z wątku A nie mogą wyprzedzić
    /// `vkEndCommandBuffer` wywołanego na wątku B (serwer dostawał `vkCmd*` po zamknięciu bufora i sterownik NVIDIA kończył się segfaultem).
    pending: std::sync::Mutex<Vec<u8>>,
    /// Dla bufora poleceń: od ostatniego `Begin`/`Reset` nagrano polecenie, które może zapisać bufor przez transfer (kopia, wypełnienie,
    /// aktualizacja, wykonanie buforów wtórnych itd.; patrz `xfer_table`). Pamięci, do których GPU pisze tylko tak, nie wymagają
    /// odświeżania po pracy bez takich poleceń.
    xfer_write: std::sync::atomic::AtomicBool,
    /// Bufory docelowe poleceń zapisu transferem nagranych od `Begin`/`Reset` oraz znacznik „nie umiemy ich wskazać” (`GPU_ICD_LAZY_XFER_GATE`).
    xfer_dst: std::sync::Mutex<Vec<u64>>,
    xfer_unknown: std::sync::atomic::AtomicBool,
}

impl DispObj {
    pub(crate) fn new(id: u64) -> DispObj {
        DispObj { loader_data: 0, id, inst: 0, pending: std::sync::Mutex::new(Vec::new()), xfer_write: std::sync::atomic::AtomicBool::new(false), xfer_dst: std::sync::Mutex::new(Vec::new()), xfer_unknown: std::sync::atomic::AtomicBool::new(false) }
    }

    /// Dopisuje zakodowane polecenie; zwraca, czy bufor osiągnął próg opróżnienia.
    fn push(&self, bytes: &[u8]) -> bool {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        p.extend_from_slice(bytes);
        p.len() >= LOCAL_FLUSH_BYTES
    }

    /// Dopisuje zebrane polecenia do `dst` (kolejność zachowana) i czyści bufor, zostawiając jego pojemność (bez ponownego rosnącego alokowania przy każdym `End`).
    fn drain_into(&self, dst: &mut Vec<u8>) {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        dst.extend_from_slice(&p);
        p.clear();
        if p.capacity() > 2 * LOCAL_FLUSH_BYTES {
            *p = Vec::new();
        }
    }

    /// Porzuca zebrane polecenia, zostawiając pojemność bufora.
    fn reset(&self) {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        p.clear();
        if p.capacity() > 2 * LOCAL_FLUSH_BYTES {
            *p = Vec::new();
        }
    }

    /// Wydaje zebrane polecenia (kolejność zachowana) i czyści bufor.
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Liczniki ruchu do pomiaru bazowego (M2): ile bajtów i obiegów kosztuje naiwne przekazywanie.
#[derive(Default, Debug)]
pub struct Stats {
    pub cmd_bytes: u64,
    pub cmd_batches: u64,
    pub memw_bytes: u64,
    /// Bajty zapisów pamięci faktycznie wysłane łączem (po kompresji LZ4).
    /// Odświeżenia pamięci według planu: całe / tylko zakresy (i ile bajtów obejmowały zakresy łącznie).
    pub refresh_whole: u64,
    pub eager_pushes: u64,
    pub mem_groups: u64,
    pub early_waits: u64,
    pub t_note_ns: u64,
    /// Czas pod blokadą instancji: cały `settle_memory` (skan + wysyłka różnic) i wysłanie partii poleceń (`Request::Cmds`) w `flush`.
    pub t_settle_ns: u64,
    pub t_cmdsend_ns: u64,
    pub t_group_ns: u64,
    pub mem_group_parts: u64,
    pub refresh_ranged: u64,
    pub refresh_ranged_bytes: u64,
    /// `vkGetDescriptorEXT`: odpowiedzi z cache / z serwera.
    pub desc_synth: u64,
    /// Skanowanie pamięci przy submit: przejścia przez jądrowe śledzenie (liczba, ns) i pełne haszowanie bez śledzenia (liczba, ns, bajty).
    pub scan_tracked_n: u64,
    pub scan_tracked_ns: u64,
    pub scan_hashed_n: u64,
    pub scan_hashed_ns: u64,
    pub scan_hashed_bytes: u64,
    pub mapped_count_max: u64,
    pub desc_hits: u64,
    pub desc_misses: u64,
    /// Chybienia cache deskryptorów według `VkDescriptorType` (0..=10; ostatnia pozycja: inne).
    pub desc_miss_by_type: [u64; 12],
    pub lazy_memories: u64,
    /// Pamięć -> (rozmiar, flagi właściwości) oraz wysyłki zapisów według pamięci: (liczba, bajty surowo, bajty na łączu). Do logu.
    pub mem_flags: std::collections::HashMap<u64, (u64, u32)>,
    pub send_by_mem: std::collections::HashMap<u64, (u64, u64, u64)>,
    pub lazy_invalidations: u64,
    /// Obiegi po sieci według polecenia: (liczba, łączny czas oczekiwania w ns). Do rankingu, co jeszcze blokuje klatki.
    pub rt_by_cmd: std::collections::HashMap<&'static str, (u64, u64)>,
    pub memr_bytes: u64,
    pub query_bytes: u64,
    pub roundtrips: u64,
    pub commands: u64,
    /// Czasy etapów `Present` (ns): submit+czekanie na GPU serwera, odczyt klatki po sieci, lokalne wyświetlenie; liczba klatek.
    pub t_wait_ns: u64,
    pub t_read_ns: u64,
    pub t_local_ns: u64,
    pub frames: u64,
    /// Skanowanie odwzorowanej pamięci przed `vkQueueSubmit`: czas (ns), przeskanowane bajty, wysłane bajty różnic i czas wysyłki.
    pub t_scan_ns: u64,
    /// Rozbicie skanu: czas `take_dirty_all` (całość) i przetwarzania zakresów w pamięciach (`changed_from_bulk_or_scan`).
    pub t_scan_bulk_ns: u64,
    pub t_scan_mem_ns: u64,
    pub scan_mem_n: u64,
    pub scan_bytes: u64,
    pub t_memsend_ns: u64,
    /// Odświeżanie odwzorowanej pamięci po oczekiwaniu (czas, liczba zapytań) oraz czas samej odpowiedzi serwera na polecenia synchroniczne.
    pub t_refresh_ns: u64,
    pub refreshes: u64,
    pub t_syncrecv_ns: u64,
    /// Diagnostyka zapisów pamięci (tylko przy `GPU_ICD_DEBUG`): strony 4 KiB nowe i powtórzone w sesji oraz wynik próbnej kompresji LZ4.
    pub pages_new: u64,
    pub pages_dup: u64,
    pub lz4_in: u64,
    pub lz4_out: u64,
    pub lz4_samples: u64,
}

impl Stats {
    /// Ranking pamięci według bajtów wysłanych na serwer: `id (rozmiar MB, flagi) wysyłek, surowo MB, łącze MB`.
    fn top_uploads(&self) -> String {
        let mut v: Vec<_> = self.send_by_mem.iter().collect();
        v.sort_by_key(|(_, (_, raw, _))| std::cmp::Reverse(*raw));
        v.iter()
            .take(6)
            .map(|(id, (n, raw, dup))| {
                let (size, fl) = self.mem_flags.get(id).copied().unwrap_or((0, 0));
                let dups = if dupstat_enabled() { format!(", powtórzone strony {} MB", dup >> 20) } else { String::new() };
                format!("{:#x} ({} MB, flagi {:#x}) {}x {} MB surowo / {} MB łącze{}", id, size >> 20, fl, n, raw >> 20, crate::link::wire_of(**id) >> 20, dups)
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Ranking poleceń według łącznego czasu obiegów: `nazwa liczba ms (średnio µs)`.
    fn top_roundtrips(&self) -> String {
        let mut v: Vec<_> = self.rt_by_cmd.iter().collect();
        v.sort_by_key(|(_, (_, ns))| std::cmp::Reverse(*ns));
        v.iter().take(14).map(|(n, (c, ns))| format!("{} {}x {:.0}ms ({:.0}µs)", n.trim_start_matches("vk"), c, *ns as f64 / 1e6, *ns as f64 / 1e3 / (*c).max(1) as f64)).collect::<Vec<_>>().join("; ")
    }

    pub fn report(&self) -> String {
        let per = |v: u64| if self.frames == 0 { 0.0 } else { v as f64 / self.frames as f64 / 1e6 };
        format!(
            "gpu-icd statystyki: strony pamięci nowe/powtórzone {}/{}, LZ4 próbka {}→{} B; skan: śledzone {} razy ({:.0} ms), haszowane {} razy ({:.0} ms, {} MB), pamięci odwzorowanych maks. {}; deskryptory (lokalnie/cache/serwer) {}/{}/{}, chybienia wg typu {:?}; odświeżenia pamięci {} ({:.0} ms; całe {}, zakresy {} po średnio {} KB), oczekiwanie na odpowiedzi serwera {:.0} ms, skan pamięci {:.0} ms ({} MB), wysyłka różnic {:.0} ms; poleceń {}, partii {}, bajty poleceń {}, zapisy pamięci {} B (na łączu {} B), odczyty pamięci {} B, zapytania {} B, obiegi po sieci {}; klatek {}: na klatkę czekanie na GPU {:.1} ms, odczyt {:.1} ms, wyświetlenie lokalne {:.1} ms",
            self.pages_new, self.pages_dup, self.lz4_in, self.lz4_out, self.scan_tracked_n, self.scan_tracked_ns as f64 / 1e6, self.scan_hashed_n, self.scan_hashed_ns as f64 / 1e6, self.scan_hashed_bytes / 1_000_000, self.mapped_count_max, self.desc_synth, self.desc_hits, self.desc_misses, self.desc_miss_by_type, self.refreshes, self.t_refresh_ns as f64 / 1e6, self.refresh_whole, self.refresh_ranged, self.refresh_ranged_bytes / self.refresh_ranged.max(1) / 1024, self.t_syncrecv_ns as f64 / 1e6, self.t_scan_ns as f64 / 1e6, self.scan_bytes / 1_000_000, self.t_memsend_ns as f64 / 1e6, self.commands, self.cmd_batches, self.cmd_bytes, self.memw_bytes, crate::link::wire_total(), self.memr_bytes, self.query_bytes, self.roundtrips, self.frames, per(self.t_wait_ns), per(self.t_read_ns), per(self.t_local_ns)
        )
    }
}

/// Flagi diagnostyczne czytane RAZ (zmienne środowiskowe nie zmieniają się w trakcie procesu, a odczyt przy każdym poleceniu
/// kosztował zauważalnie przy setkach tysięcy poleceń na sekundę).
pub struct Flags {
    /// L1: przy odczycie leniwym skanuj tylko pamięć, której okno pobieramy (`GPU_ICD_LAZY_SCAN_ONE=1`), nie całą arenę.
    pub lazy_scan_one: bool,
    /// G3: lokalna, monotoniczna odpowiedź na `vkGetSemaphoreCounterValue` z odświeżaniem w tle (`GPU_ICD_SEM_CACHE=1`).
    pub sem_cache: bool,
    /// G1: spekulacyjny `vkGetDescriptorEXT` zaraz po `vkCreateImageView` (`GPU_ICD_DESC_PREFETCH=1`).
    pub desc_prefetch: bool,
    /// `GPU_ICD_DESC_CHAN=1`: zapytania `vkGetDescriptorEXT`, które nie dały się obsłużyć lokalnie, idą kanałem odczytów (wątek odczytu serwera), a nie strumieniem sterującym za pakietami poleceń.
    pub desc_chan: bool,
    pub debug: bool,
    pub trace: bool,
    pub periodic: bool,
    /// Doświadczalnie: nie odświeżaj z serwera pamięci, które nie są HOST_CACHED (`GPU_ICD_NO_REFRESH_UNCACHED=1`).
    pub no_refresh_uncached: bool,
    /// Skan odwzorowanej pamięci przy każdym `vkQueueSubmit` (dawne zachowanie) zamiast odroczonego do wysłania partii.
    pub eager_scan: bool,
    /// `GPU_ICD_NO_XFER_TRACK=1`: odświeżaj pamięci tylko-transferowe po każdej pracy (dawne zachowanie).
    pub no_xfer_track: bool,
    /// `GPU_ICD_EAGER_PUSH_US=<µs>`: przy `vkEndCommandBuffer` wypychamy zapisy aplikacji do odwzorowanej pamięci, jeśli od poprzedniego skanu minęło tyle
    /// mikrosekund (0 = wyłączone; domyślnie 0: w TR nie dało powtarzalnego zysku). Łącze pracuje wtedy, gdy gra jeszcze nagrywa polecenia, a nie dopiero przy `vkQueueSubmit`.
    pub eager_push_us: u64,
    /// `GPU_ICD_EARLY_WAIT=0` wyłącza, `=1` wymusza (też poza vkd3d), domyślnie (brak zmiennej) tylko dla silnika "vkd3d".
    pub early_wait: Option<bool>,
    /// Odczyt leniwy pamięci HOST_CACHED (domyślnie włączony; `GPU_ICD_NO_LAZY=1` wyłącza).
    pub lazy: bool,
    /// Spekulatywne odpowiedzi `vkAllocateDescriptorSets` z księgowości puli po stronie klienta (domyślnie włączone; `GPU_ICD_NO_DESC_SPEC=1`
    /// wyłącza). ATS robi ich 1,8 mln na przebieg po 125 µs obiegu (ok. 18 ms z klatki 22 ms), więc to największy koszt. Bezpieczeństwo: zapas w puli
    /// (`DESC_SPEC_MARGIN`) i audyt: co `DESC_SPEC_AUDIT_EVERY`-ta alokacja idzie synchronicznie; odmowa serwera tam, gdzie przewidzieliśmy
    /// sukces, wyłącza spekulację na stałe.
    pub desc_spec: bool,
    /// Wyłączniki do szukania przyczyn zawieszeń: `GPU_ICD_LOCKED_WAIT=1` (czekanie na odpowiedź z blokadą instancji, jak dawniej).
    pub locked_wait: bool,
    /// Odcinkowe oczekiwania na semafory i fence'e (`GPU_ICD_SLICE_WAIT=1`): doświadczalne, domyślnie wyłączone do czasu testu w grze.
    pub slice_wait: bool,
    /// Szybka ścieżka poleceń `vkCmd*` bez blokady instancji (domyślnie włączona; `GPU_ICD_NO_FASTPATH=1` wyłącza). Dawny crash sterownika
    /// NVIDIA na serwerze miał przyczynę w buforach per wątek zamiast per bufor poleceń; od naprawy pełne sesje Cyberpunka przechodzą.
    pub fastpath: bool,
}

/// `GPU_ICD_LOCKLESS`: 1 = oba polecenia, 2 = tylko `vkEndCommandBuffer`, 3 = tylko `vkResetCommandPool`.
fn lockless_mode() -> u8 {
    static V: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *V.get_or_init(|| if flags().eager_push_us == 0 { std::env::var("GPU_ICD_LOCKLESS").ok().and_then(|v| v.parse().ok()).unwrap_or(0) } else { 0 })
}

pub fn flags() -> &'static Flags {
    static F: std::sync::OnceLock<Flags> = std::sync::OnceLock::new();
    F.get_or_init(|| Flags {
        desc_prefetch: std::env::var_os("GPU_ICD_DESC_PREFETCH").is_some(),
        desc_chan: std::env::var("GPU_ICD_DESC_CHAN").is_ok_and(|v| v == "1"),
        sem_cache: on_by_default("GPU_ICD_SEM_CACHE"),
        lazy_scan_one: on_by_default("GPU_ICD_LAZY_SCAN_ONE"),
        no_refresh_uncached: std::env::var_os("GPU_ICD_NO_REFRESH_UNCACHED").is_some(),
        eager_scan: std::env::var_os("GPU_ICD_EAGER_SCAN").is_some(),
        no_xfer_track: std::env::var_os("GPU_ICD_NO_XFER_TRACK").is_some(),
        early_wait: std::env::var("GPU_ICD_EARLY_WAIT").ok().map(|v| v != "0"),
        eager_push_us: std::env::var("GPU_ICD_EAGER_PUSH_US").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
        lazy: std::env::var_os("GPU_ICD_NO_LAZY").is_none(),
        desc_spec: std::env::var_os("GPU_ICD_NO_DESC_SPEC").is_none(),
        locked_wait: std::env::var_os("GPU_ICD_LOCKED_WAIT").is_some(),
        slice_wait: std::env::var_os("GPU_ICD_SLICE_WAIT").is_some(),
        fastpath: std::env::var_os("GPU_ICD_NO_FASTPATH").is_none(),
        debug: std::env::var_os("GPU_ICD_DEBUG").is_some(),
        trace: std::env::var_os("GPU_ICD_TRACE").is_some(),
        // Cykliczne liczniki co 5 s: `GPU_ICD_STATS=periodic` albo (jak dotąd) razem z `GPU_ICD_DEBUG`.
        periodic: std::env::var("GPU_ICD_STATS").is_ok_and(|v| v == "periodic") || std::env::var_os("GPU_ICD_DEBUG").is_some(),
    })
}

/// Lokalna kopia odwzorowanej pamięci (M2a: całe obiekty, M3: tylko zmienione strony).
pub struct Shadow {
    data: crate::memtrack::PageAlignedBuf,
    mapped: bool,
    /// Stan stron znany serwerowi: wysyłamy i odbieramy tylko różnice.
    pages: gpu_proto::pagediff::PageTracker,
    /// Jądrowe śledzenie zapisów aplikacji (duże pamięci): zamiast skrótów całej pamięci sprawdzamy tylko zapisane strony.
    tracker: Option<crate::memtrack::Tracker>,
    /// Odczyt leniwy (`lazymap`): po oczekiwaniu na GPU strony są tylko unieważniane, a pobierane przy dotknięciu przez aplikację.
    lazy: Option<std::sync::Arc<crate::lazymap::LazyRegion>>,
    /// Wersja (bilet odpowiedzi + 1) danych serwera zapisanych na każdej stronie 4 KiB: odpowiedź o niższym bilecie nie nadpisze nowszej.
    /// Przy zwalnianiu blokady na czas oczekiwania odpowiedzi trafiają do pamięci w dowolnej kolejności, a serwer liczy różnice względem
    /// poprzedniej wysłanej: starsza różnica zastosowana po nowszej cofnęłaby strony do nieaktualnej treści (np. wartości fence'a).
    ver: Vec<u64>,
    /// Kopia treści, którą serwer ma po ostatnim zapisie lub odczycie (`None`: pamięć za duża albo wyłączone `GPU_ICD_NO_RUNS`): pozwala wysyłać tylko linie
    /// 64 B różniące się od niej, bo ok. 60% bajtów w zmienionych stronach buforów dynamicznych DXVK jest identyczne z poprzednio wysłanymi.
    prev: Option<Vec<u8>>,
    /// Strony 4 KiB, których treść serwera jest znana (cała strona była wysłana albo odebrana): linie niezmienione względem `prev` pomijamy tylko na takich
    /// stronach. Pierwszy zapis strony idzie w całości, bo pamięć serwera na początku nie jest zerowa (pominięcie zerowych linii zostawiłoby tam śmieci).
    prev_ok: Vec<bool>,
}

/// Największa pamięć, dla której trzymamy kopię poprzedniej treści (RAM laptopa jest ciasny: 6,6 GB).
const PREV_MAX_BYTES: usize = 80 << 20;
/// Granulacja różnic i największa luka między różniącymi się liniami, którą scalamy w jeden fragment (koszt nagłówka fragmentu to 12 B).
const RUN_LINE: usize = 64;
const RUN_MERGE_GAP: usize = 128;

/// Fragmenty `chunk`, które różnią się od `prev` (tej samej długości): linie `RUN_LINE` bajtów, luki do `RUN_MERGE_GAP` scalone; `(początek, koniec)`.
fn diff_runs(chunk: &[u8], prev: &[u8], forced: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0usize;
    while pos < chunk.len() {
        let end = (pos + RUN_LINE).min(chunk.len());
        // `forced`: zakresy (posortowane, rozłączne), które idą zawsze w całości (strony bez znanej treści serwera).
        let is_forced = forced.iter().any(|&(a, b)| a < end && pos < b);
        if is_forced || chunk[pos..end] != prev[pos..end] {
            match runs.last_mut() {
                Some(last) if pos - last.1 <= RUN_MERGE_GAP => last.1 = end,
                _ => runs.push((pos, end)),
            }
        }
        pos = end;
    }
    runs
}

/// Plan zapisu kawałka `chunk` (leżącego pod `base` w pamięci): fragmenty `(przesunięcie w pamięci, długość)` i ich sklejone bajty. Strony bez znanej treści
/// serwera (`prev_ok == false`) idą w całości; kopia `prev` i flagi są po planie aktualne (serwer po wykonaniu zapisu ma w nich to samo co klient).
fn plan_runs(chunk: &[u8], base: usize, prev: &mut [u8], prev_ok: &mut [bool]) -> (Vec<(u64, u32)>, Vec<u8>) {
    let pages = base / 4096..(base + chunk.len()).div_ceil(4096);
    let forced: Vec<(usize, usize)> = pages.clone().filter(|&p| !prev_ok[p]).map(|p| ((p * 4096).saturating_sub(base), ((p + 1) * 4096).min(base + chunk.len()) - base)).collect();
    let (mut runs, mut raw) = (Vec::new(), Vec::new());
    for (a, b) in diff_runs(chunk, &prev[base..base + chunk.len()], &forced) {
        runs.push(((base + a) as u64, (b - a) as u32));
        raw.extend_from_slice(&chunk[a..b]);
        prev[base + a..base + b].copy_from_slice(&chunk[a..b]);
    }
    for p in pages {
        prev_ok[p] = true;
    }
    (runs, raw)
}

fn runs_verify() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("GPU_ICD_RUNS_VERIFY").is_some())
}

fn runs_enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Opt-in (`GPU_ICD_RUNS=1`) do czasu poprawki: pierwsza wersja pomijała linie zerowe nigdy niewysłanej strony, więc serwer zostawał z jej starą treścią.
    *V.get_or_init(|| std::env::var_os("GPU_ICD_RUNS").is_some() && std::env::var_os("GPU_ICD_NO_RUNS").is_none())
}

/// Zapas puli (zestawy i deskryptory każdego typu), poniżej którego alokacje zestawów idą synchronicznie, oraz częstotliwość audytu.
pub const DESC_SPEC_MARGIN: u32 = 64;
/// Audyt co 1024. alokację (przy 900 alokacjach na klatkę w ATS audyt co 64. kosztował 17 ms z klatki 166 ms), a na początku gęściej (co 8. z pierwszych 256).
const DESC_SPEC_AUDIT_EVERY: u64 = 1024;
static DESC_SPEC_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DESC_SPEC_BROKEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Zakres rozmiarów pamięci z odczytem leniwym (GravityMark: 8 MB pamięć bez cache odświeżana po każdym oczekiwaniu = 21 ms na żądanie): mniejsze są tanie do odświeżenia, większe zajęłyby za dużo pamięci na kopię.
fn lazy_all() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("GPU_ICD_LAZY_ALL").is_some())
}

const LAZY_MIN: usize = 64 * 1024;
const LAZY_MAX: usize = 256 * 1024 * 1024;

/// Od tego rozmiaru pamięć ma jądrowe śledzenie zapisów (mniejsze są tanie do przeskanowania w całości).
const TRACK_FROM: usize = 1024 * 1024;

impl Shadow {
    pub fn new(len: usize) -> Shadow {
        // Preferowana jest wspólna arena (jedno wywołanie skanu dla wszystkich pamięci, także małych); przy jej braku osobny bufor z własnym
        // śledzeniem (duże pamięci) albo pełnym skanem skrótów (małe).
        if let Some(data) = crate::memtrack::PageAlignedBuf::new_in_arena(len) {
            return Shadow { ver: vec![0; len.div_ceil(4096)], data, mapped: false, pages: gpu_proto::pagediff::PageTracker::new(len), tracker: None, lazy: None, prev: None, prev_ok: Vec::new() };
        }
        let data = crate::memtrack::PageAlignedBuf::new(len);
        let tracker = if len >= TRACK_FROM && std::env::var("GPU_ICD_NO_MEMTRACK").is_err() { crate::memtrack::Tracker::new(data.as_ptr(), data.capacity()) } else { None };
        Shadow { ver: vec![0; len.div_ceil(4096)], data, mapped: false, pages: gpu_proto::pagediff::PageTracker::new(len), tracker, lazy: None, prev: None, prev_ok: Vec::new() }
    }

    /// Pamięć z odczytem leniwym (podwójne odwzorowanie `memfd` zarejestrowane w `userfaultfd`); `None`, gdy jądro tego nie obsługuje.
    pub fn new_lazy(len: usize, memory: u64, owner: usize) -> Option<Shadow> {
        let data = crate::memtrack::PageAlignedBuf::new_shared(len)?;
        let region = crate::lazymap::LazyRegion::register(memory, owner, data.app_ptr(), data.as_ptr(), data.capacity())?;
        let Some(tracker) = crate::memtrack::Tracker::attached(data.app_ptr(), data.capacity()) else {
            region.unregister();
            return None;
        };
        Some(Shadow { ver: vec![0; len.div_ceil(4096)], data, mapped: false, pages: gpu_proto::pagediff::PageTracker::new(len), tracker: Some(tracker), lazy: Some(region), prev: None, prev_ok: Vec::new() })
    }

    /// Wskaźnik dla aplikacji (`vkMapMemory`): widok objęty obsługą błędów stron albo zwykły bufor.
    pub fn app_ptr(&self) -> *mut u8 {
        self.data.app_ptr()
    }

    /// Zakresy zmienione przez aplikację od ostatniego wysłania. Z jądrowym śledzeniem sprawdzamy tylko zapisane strony
    /// (potwierdzone skrótem, więc strony zapisane bez zmiany treści nie idą do sieci); bez niego skanujemy całość.
    pub fn dirty_ranges(&mut self) -> Vec<(usize, usize)> {
        self.dirty_ranges_timed().0
    }

    /// Jak `dirty_ranges`, ale zwraca też, czy użyto jądrowego śledzenia (`true`) i ile bajtów zahaszowano w pełnym skanie (0 przy śledzeniu).
    pub fn dirty_ranges_timed(&mut self) -> (Vec<(usize, usize)>, bool, usize) {
        if let (Some(off), Some(a)) = (self.data.arena_offset(), crate::memtrack::arena()) {
            if let Some(cand) = a.take_dirty_range(off, self.data.capacity()) {
                return (self.pages.changed_within(&self.data, &cand), true, 0);
            }
        }
        if let Some(t) = &self.tracker {
            match t.take_dirty(0, self.data.capacity()) {
                Some(mut cand) => {
                    // Pamięć z odczytem leniwym: strony zrzucone przez `invalidate` straciły flagę "zapisane", więc zawsze je weryfikujemy skrótami.
                    if let Some(r) = &self.lazy {
                        cand.extend(r.take_recheck());
                    }
                    return (self.pages.changed_within(&self.data, &cand), true, 0);
                }
                None => self.tracker = None, // śledzenie przestało działać: wracamy do pełnego skanowania
            }
        }
        let n = self.data.len();
        (self.pages.changed(&self.data, usize::MAX).0, false, n)
    }

    /// Wpisuje dane serwera `body` pod `a`, ale tylko na strony, na których nie ma jeszcze nowszej odpowiedzi (`ticket` to bilet tej).
    pub fn apply_at(&mut self, a: usize, body: &[u8], ticket: u64) {
        const P: usize = 4096;
        let end = a + body.len();
        if end > self.data.len() || body.is_empty() {
            return;
        }
        let mut p = a / P;
        while p * P < end {
            let (ps, pe) = ((p * P).max(a), ((p + 1) * P).min(end));
            if self.ver.get(p).is_some_and(|v| *v <= ticket) {
                self.data[ps..pe].copy_from_slice(&body[ps - a..pe - a]);
                // Kopia poprzedniej treści śledzi to, co serwer ma po odczycie: inaczej linia, którą GPU zmieniło, a aplikacja zapisała z powrotem, wyglądałaby na niezmienioną.
                if let Some(prev) = self.prev.as_mut() {
                    prev[ps..pe].copy_from_slice(&body[ps - a..pe - a]);
                    if ps == p * P && (pe == (p + 1) * P || pe == self.data.len()) {
                        self.prev_ok[p] = true;
                    }
                }
                self.ver[p] = ticket + 1;
            }
            p += 1;
        }
        self.mark_synced(a, end);
    }

    /// Zmienione zakresy: ze zbiorczego skanu areny (jeśli pamięć w niej leży i skan się udał), w przeciwnym razie skan pojedynczy.
    pub fn changed_from_bulk_or_scan(&mut self, bulk: Option<&[(usize, usize)]>) -> (Vec<(usize, usize)>, bool, usize) {
        if let Some(b) = bulk {
            if let Some(r) = self.changed_from_bulk(b) {
                return (r, true, 0);
            }
        }
        self.dirty_ranges_timed()
    }

    /// Zmienione zakresy tej pamięci na podstawie zbiorczego skanu areny (`bulk`: posortowane zakresy `[od, do)` w offsetach areny); `None`,
    /// gdy pamięć nie leży w arenie. Strony zapisane bez zmiany treści odsiewa porównanie skrótów, jak przy skanie pojedynczym.
    pub fn changed_from_bulk(&mut self, bulk: &[(usize, usize)]) -> Option<Vec<(usize, usize)>> {
        let off = self.data.arena_offset()?;
        let end = off + self.data.capacity();
        let first = bulk.partition_point(|r| r.1 <= off);
        let cand: Vec<(usize, usize)> = bulk[first..].iter().take_while(|r| r.0 < end).map(|r| (r.0.max(off) - off, r.1.min(end) - off)).collect();
        if cand.is_empty() {
            return Some(Vec::new());
        }
        Some(self.pages.changed_within(&self.data, &cand))
    }

    pub fn mark_synced(&mut self, from: usize, to: usize) {
        self.pages.mark_synced(&self.data, from, to);
    }
}

impl Drop for Shadow {
    fn drop(&mut self) {
        if let Some(r) = &self.lazy {
            r.unregister();
        }
    }
}

/// Tłumaczy uchwyty dyspozycyjne (wskaźnik na obiekt -> identyfikator pod offsetem 8); reszta to identyfikatory.
struct IcdCtx;

impl Ctx for IcdCtx {
    fn handle_to_wire(&self, ty: &str, raw: u64) -> Result<u64, CodecError> {
        if raw != 0 && DISPATCHABLE.contains(&ty) {
            // SAFETY: uchwyty dyspozycyjne to wskaźniki na obiekty ICD z identyfikatorem pod offsetem 8.
            Ok(unsafe { std::ptr::read_unaligned((raw as *const u8).add(8) as *const u64) })
        } else {
            Ok(raw)
        }
    }
    fn wire_to_handle(&self, _ty: &str, wire: u64) -> Result<u64, CodecError> {
        Err(CodecError::Handle(wire))
    }
}

impl InstState {
    pub(crate) fn alloc_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn lose(&mut self) {
        self.device_lost = true;
    }

    /// Wysyła zgromadzoną partię poleceń (bez czekania na odpowiedź).
    pub(crate) fn flush(&mut self) {
        if self.scan_pending {
            let t_s = std::time::Instant::now();
            self.settle_memory();
            SETTLE_NS[0].fetch_add(t_s.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            SETTLE_BY[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if self.batch.is_empty() {
            return;
        }
        // Następna partia ma od razu pojemność poprzedniej (bez wielokrotnego podwajania i kopiowania przy każdym wzroście).
        let next = Vec::with_capacity(self.batch.len().min(4 << 20));
        let data = std::mem::replace(&mut self.batch, next);
        self.stats.cmd_bytes += data.len() as u64;
        self.stats.cmd_batches += 1;
        let t = std::time::Instant::now();
        if self.client.send(&Request::Cmds { data }).is_err() {
            self.lose();
        }
        self.stats.t_cmdsend_ns += t.elapsed().as_nanos() as u64;
    }

    /// Wysyła tylko linie 64 B różniące się od kopii poprzedniej treści (`Shadow::prev`), scalone w fragmenty, jednym żądaniem `MemWriteRuns` na kawałek
    /// do `MEM_CHUNK`; zwraca `false`, gdy się nie da (brak kopii, wyłączone, zbyt duża pamięć) i trzeba wysłać zakres w całości.
    fn send_runs(&mut self, memory: u64, offset: usize, data: &[u8]) -> bool {
        if !runs_enabled() {
            return false;
        }
        // Różnice względem `prev` są poprawne tylko wtedy, gdy zawartość serwera zmieniamy wyłącznie my: pamięć, do której GPU może pisać (bufory ze zapisem, obrazy,
        // nieznane), może na serwerze różnić się od `prev`, a zapis tej samej wartości co poprzednio nadal musi ją tam przywrócić. Dlatego tylko `Plan::Skip`.
        let plan = self.gpuw.plan(memory);
        {
            static SEEN: std::sync::Mutex<Option<std::collections::HashSet<u64>>> = std::sync::Mutex::new(None);
            if SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(memory) {
                eprintln!("gpu-icd: runs: pamięć {memory:#x}: plan GPU {plan:?} => {} ({})", if plan == crate::gpuwrite::Plan::Skip { "różnice" } else { "całe zakresy" }, self.gpuw.describe(memory));
            }
        }
        if plan != crate::gpuwrite::Plan::Skip {
            return false;
        }
        let Some(s) = self.mems.get_mut(&memory) else { return false };
        if s.data.len() > PREV_MAX_BYTES {
            return false;
        }
        if s.prev.is_none() {
            // Serwer i klient zakładają, że pamięć na początku jest wyzerowana (jak `PageTracker::new`).
            s.prev = Some(vec![0u8; s.data.len()]);
            s.prev_ok = vec![false; s.data.len().div_ceil(4096)];
        }
        self.flush();
        self.stats.memw_bytes += data.len() as u64;
        let mut chunk_start = 0usize;
        while chunk_start < data.len() {
            let chunk_end = (chunk_start + write_chunk().min(MAX_BATCH)).min(data.len());
            let base = offset + chunk_start;
            let Some(s) = self.mems.get_mut(&memory) else { return true };
            let Some(prev) = s.prev.as_mut() else { return false };
            let chunk = &data[chunk_start..chunk_end];
            let (runs, raw) = plan_runs(chunk, base, prev, &mut s.prev_ok);
            // Skróty całych stron dotkniętych zapisem (po zapisie): serwer ustawia je w swoim śledzeniu, bo stron nie dostał w całości.
            let first_page = base / 4096;
            let last_page = (base + chunk.len()).div_ceil(4096);
            let pages: Vec<(u32, u64)> = (first_page..last_page).filter_map(|i| s.pages.hash(i).map(|h| (i as u32, h))).collect();
            if !runs.is_empty() {
                let acct = self.stats.send_by_mem.entry(memory).or_insert((0, 0, 0));
                acct.0 += 1;
                acct.1 += raw.len() as u64;
                // Porównujemy z KOPIĄ `prev` po planie (to, co klient uważa, że serwer ma), a nie z żywą pamięcią aplikacji: ta zmienia się podczas wysyłki.
                let verify_runs = if runs_verify() { Some((runs.clone(), prev[base..base + chunk.len()].to_vec())) } else { None };
                if self.client.send_mem_runs(memory, runs, pages, raw).is_err() {
                    self.lose();
                }
                if let Some((sent, believed)) = verify_runs {
                    self.verify_runs(memory, base, &believed, &sent);
                }
            }
            chunk_start = chunk_end;
        }
        true
    }

    /// Diagnostyka (`GPU_ICD_RUNS_VERIFY=1`): po wysłaniu fragmentów czyta ten sam zakres z serwera i porównuje z tym, co klient miał w chwili wysyłki.
    /// Rozróżnia różnice w fragmentach wysłanych (uszkodzony transfer) i w pominiętych (serwer ma starą treść niezmienionych linii).
    fn verify_runs(&mut self, memory: u64, base: usize, chunk: &[u8], sent: &[(u64, u32)]) {
        // `chunk`: kopia tego, co klient uważa, że serwer ma po zapisie (`prev` po planie).
        static REPORTED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let Ok(Response::Data(server)) = self.client.call(&Request::MemRead { memory, offset: base as u64, len: chunk.len() as u32 }) else { return };
        if server.len() != chunk.len() || server == chunk {
            return;
        }
        let in_sent = |off: usize| sent.iter().any(|&(o, l)| (o as usize) <= base + off && base + off < o as usize + l as usize);
        let (mut diff_sent, mut diff_skipped, mut first) = (0usize, 0usize, None);
        for (i, (a, b)) in chunk.iter().zip(&server).enumerate() {
            if a != b {
                first.get_or_insert(i);
                if in_sent(i) {
                    diff_sent += 1;
                } else {
                    diff_skipped += 1;
                }
            }
        }
        if REPORTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
            eprintln!("gpu-icd: RUNS ROZJAZD pamięć {memory:#x} zakres {base:#x}+{:#x}: różnych bajtów we wysłanych fragmentach {diff_sent}, w pominiętych liniach {diff_skipped}, pierwszy przy +{:#x} (fragmentów wysłano {})", chunk.len(), first.unwrap_or(0), sent.len());
        }
    }

    /// Księgowość zapisu pamięci przed wysłaniem (kopia poprzedniej treści, statystyki, diagnostyka); wysyła zaległe polecenia.
    fn note_mem_send(&mut self, memory: u64, offset: u64, data: &[u8]) {
        if xorstat_enabled() {
            let len = self.mems.get(&memory).map_or(0, |m| m.data.len());
            xorstat_note(memory, len, offset as usize, data);
        }
        // Zapis w całości (np. `vkFlushMappedMemoryRanges`, `vkUnmapMemory`) zmienia to, co serwer ma: kopia poprzedniej treści musi to odzwierciedlać.
        if let Some(s) = self.mems.get_mut(&memory) {
            let (off, total) = (offset as usize, s.data.len());
            if let Some(dst) = s.prev.as_mut().and_then(|prev| prev.get_mut(off..off + data.len())) {
                dst.copy_from_slice(data);
                // Strony objęte zapisem w całości mają znaną treść na serwerze.
                for p in off.div_ceil(4096)..(off + data.len()) / 4096 {
                    s.prev_ok[p] = true;
                }
                if off + data.len() == total && !total.is_multiple_of(4096) {
                    s.prev_ok[total / 4096] = true;
                }
            }
        }
        self.flush();
        if flags().debug {
            self.survey_write(data);
        }
        self.stats.memw_bytes += data.len() as u64;
        if diffstat_enabled() {
            let len = self.mems.get(&memory).map_or(0, |m| m.data.len());
            diffstat_note(memory, len, offset as usize, data);
        }
        if dump_enabled() {
            dump_sample(memory, data);
        }
        if rec_enabled() && self.stats.mem_flags.get(&memory).is_some_and(|f| f.1 == 7) {
            rec_write(memory, offset, data);
        }
        let mut dup = 0u64;
        if dupstat_enabled() {
            // Diagnostyka `GPU_ICD_DUPSTAT`: ile bajtów wysyłanych stron (4 KiB od początku fragmentu) już wcześniej wysłaliśmy (potencjał cache zawartości na serwerze).
            for page in data.as_chunks::<4096>().0 {
                let h = gpu_proto::pagediff::page_hash(page);
                if self.seen_pages.len() < 8_000_000 && !self.seen_pages.insert(h) {
                    dup += 4096;
                }
            }
        }
        let acct = self.stats.send_by_mem.entry(memory).or_insert((0, 0, 0));
        acct.0 += 1;
        acct.1 += data.len() as u64;
        acct.2 += dup;
    }

    fn send_mem(&mut self, memory: u64, offset: u64, data: &[u8]) {
        self.note_mem_send(memory, offset, data);
        let step = write_chunk().min(MAX_BATCH);
        for (i, chunk) in data.chunks(step).enumerate() {
            let at = offset + (i * step) as u64;
            // Kompresję LZ4, CRC i kodowanie ramki robi wątek nadawczy (poza blokadą instancji); tu tylko kopia bajtów.
            if self.client.send_mem(memory, at, chunk.to_vec()).is_err() {
                self.lose();
            }
        }
    }

    /// Kilka fragmentów jednej pamięci: gdy kodowanie z prefiksem jest włączone, idą jedną ramką (mniej ramek, zadań kompresji i flushy na serwerze).
    fn send_mem_group(&mut self, memory: u64, parts: &[(u64, &[u8])]) {
        if parts.len() < 2 || !crate::link::Link::pfx_enabled() {
            for (o, d) in parts {
                self.send_mem(memory, *o, d);
            }
            return;
        }
        let t0 = std::time::Instant::now();
        for (o, d) in parts {
            self.note_mem_send(memory, *o, d);
        }
        let t1 = std::time::Instant::now();
        self.stats.mem_groups += 1;
        self.stats.mem_group_parts += parts.len() as u64;
        if self.client.send_mem_group(memory, parts).is_err() {
            self.lose();
        }
        self.stats.t_note_ns += (t1 - t0).as_nanos() as u64;
        self.stats.t_group_ns += t1.elapsed().as_nanos() as u64;
    }

    /// Diagnostyka (tylko przy `GPU_ICD_DEBUG`): ile stron 4 KiB wysyłanych w tej sesji już wcześniej widzieliśmy (potencjał cache
    /// zawartości po stronie serwera) i jak dobrze kompresuje się próbka danych (potencjał LZ4).
    fn survey_write(&mut self, data: &[u8]) {
        for page in data.chunks(4096) {
            let h = gpu_proto::pagediff::page_hash(page);
            if self.seen_pages.len() < 8_000_000 {
                if self.seen_pages.insert(h) {
                    self.stats.pages_new += 1;
                } else {
                    self.stats.pages_dup += 1;
                }
            }
        }
        // Próbka: co 16. zapis do 256 KiB.
        self.stats.lz4_samples += 1;
        if self.stats.lz4_samples % 16 == 1 {
            let sample = &data[..data.len().min(256 * 1024)];
            self.stats.lz4_in += sample.len() as u64;
            self.stats.lz4_out += gpu_proto::video::compress_lz4(sample).len() as u64;
        }
    }

    /// Odroczone skanowanie odwzorowanej pamięci (patrz `scan_pending`): zapisy pamięci idą na serwer PRZED partią poleceń, która zawiera
    /// zgłoszenia (`vkQueueSubmit`), więc serwer wykonuje je na aktualnej zawartości. Partia jest odkładana na czas skanu, bo `send_mem`
    /// wysyła zaległe polecenia przed każdym zapisem pamięci.
    pub(crate) fn settle_memory(&mut self) {
        self.scan_pending = false;
        crate::prescan::SCAN_PENDING.store(false, std::sync::atomic::Ordering::Relaxed);
        let t = std::time::Instant::now();
        let held = std::mem::take(&mut self.batch);
        self.write_mapped();
        let mut tail = std::mem::replace(&mut self.batch, held);
        self.batch.append(&mut tail);
        self.stats.t_settle_ns += t.elapsed().as_nanos() as u64;
    }

    /// Jak `settle_memory`, ale tylko dla JEDNEJ pamięci i bez zerowania `scan_pending`: odczyt leniwy musi wysłać zapisy aplikacji do okna, które zaraz
    /// nadpisze danymi serwera, a zapisy do innych pamięci nie są zagrożone (pełny skan areny kosztował ok. 680 µs przy każdym z 83 tys. błędów strony).
    pub(crate) fn settle_memory_one(&mut self, id: u64) {
        if crate::prescan::has_backlog() {
            // Zakresy zabrane jądru poza blokadą nie są widoczne dla skanu pojedynczej pamięci: wysyłamy je wspólną drogą.
            let held = std::mem::take(&mut self.batch);
            self.write_mapped();
            let mut tail = std::mem::replace(&mut self.batch, held);
            self.batch.append(&mut tail);
            return;
        }
        let t = std::time::Instant::now();
        let held = std::mem::take(&mut self.batch);
        self.write_mapped_ids(vec![id], None);
        let mut tail = std::mem::replace(&mut self.batch, held);
        self.batch.append(&mut tail);
        self.stats.t_settle_ns += t.elapsed().as_nanos() as u64;
    }

    /// Przed `vkQueueSubmit`: serwer musi zobaczyć wszystko, co aplikacja wpisała w odwzorowaną pamięć.
    fn write_mapped(&mut self) {
        let ids: Vec<u64> = self.mems.iter().filter(|(_, s)| s.mapped).map(|(i, _)| *i).collect();
        self.stats.mapped_count_max = self.stats.mapped_count_max.max(ids.len() as u64);
        // Zapisy aplikacji do wszystkich pamięci w arenie dostajemy jednym skanem; pamięci bez zapisów w ogóle nie są dotykane.
        let t_bulk = std::time::Instant::now();
        let in_arena = ids.iter().any(|i| self.mems.get(i).is_some_and(|s| s.data.arena_offset().is_some()));
        // Zakresy zebrane wcześniej poza blokadą (patrz `prescan`) zawsze wchodzą do wysyłki; gdy są kompletne (ścieżka oczekiwania), pełny skan odpada.
        let (mut backlog, complete) = crate::prescan::take(std::mem::take(&mut self.prescan_fast));
        let bulk: Option<Vec<(usize, usize)>> = if !in_arena {
            None
        } else if complete {
            Some(backlog)
        } else {
            let scanned = crate::memtrack::arena().and_then(|a| a.take_dirty_all());
            match scanned {
                Some(mut r) => {
                    r.append(&mut backlog);
                    crate::prescan::merge(&mut r);
                    Some(r)
                }
                None => None,
            }
        };
        if bulk.is_some() {
            let ns = t_bulk.elapsed().as_nanos() as u64;
            self.stats.t_scan_bulk_ns += ns;
            self.stats.t_scan_ns += ns;
            self.stats.scan_tracked_n += 1;
            self.stats.scan_tracked_ns += ns;
        }
        self.write_mapped_ids(ids, bulk);
    }

    /// Wysyła zapisy aplikacji dla podanych pamięci (`bulk`: wynik skanu zbiorczego areny albo `None` = skan każdej z osobna).
    fn write_mapped_ids(&mut self, ids: Vec<u64>, bulk: Option<Vec<(usize, usize)>>) {
        for id in ids {
            let t0 = std::time::Instant::now();
            let Some(((ranges, tracked, hashed), len)) = self.mems.get_mut(&id).map(|s| (s.changed_from_bulk_or_scan(bulk.as_deref()), s.data.len())) else { continue };
            let ns = t0.elapsed().as_nanos() as u64;
            self.stats.t_scan_mem_ns += ns;
            self.stats.scan_mem_n += 1;
            self.stats.t_scan_ns += ns;
            if tracked {
                self.stats.scan_tracked_ns += ns;
            } else {
                self.stats.scan_hashed_n += 1;
                self.stats.scan_hashed_ns += ns;
                self.stats.scan_hashed_bytes += hashed as u64;
            }
            self.stats.scan_bytes += len as u64;
            if ranges.is_empty() {
                continue;
            }
            let Some(p) = self.mems.get(&id).map(|s| s.data.as_ptr()) else { continue };
            let t1 = std::time::Instant::now();
            // Małe fragmenty jednej pamięci składamy w ramki do GROUP_MAX_BYTES (średnio 8 KB na fragment, ok. 750 ramek na klatkę w TR).
            const GROUP_MAX_BYTES: usize = 256 * 1024;
            let mut group: Vec<(u64, &[u8])> = Vec::new();
            let mut group_bytes = 0usize;
            for (a, b) in ranges {
                // SAFETY: bufor kopii nie zmienia adresu ani rozmiaru po utworzeniu; zakres leży w jego granicach.
                let data = unsafe { std::slice::from_raw_parts(p.add(a), b - a) };
                if self.send_runs(id, a, data) {
                    continue;
                }
                if data.len() >= GROUP_MAX_BYTES {
                    self.send_mem(id, a as u64, data);
                    continue;
                }
                group.push((a as u64, data));
                group_bytes += data.len();
                if group_bytes >= GROUP_MAX_BYTES || group.len() >= 512 {
                    self.send_mem_group(id, &group);
                    group.clear();
                    group_bytes = 0;
                }
            }
            if !group.is_empty() {
                self.send_mem_group(id, &group);
            }
            self.stats.t_memsend_ns += t1.elapsed().as_nanos() as u64;
        }
    }


    pub(crate) fn read_mem(&mut self, memory: u64, offset: u64, len: usize) -> Option<Vec<u8>> {
        self.flush();
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let n = (len - out.len()).min(MEM_CHUNK);
            self.stats.roundtrips += 1;
            self.stats.memr_bytes += n as u64;
            match self.client.call(&Request::MemRead { memory, offset: offset + out.len() as u64, len: n as u32 }) {
                Ok(Response::Data(d)) if d.len() == n => out.extend(d),
                _ => {
                    self.lose();
                    return None;
                }
            }
        }
        Some(out)
    }

    /// Czyta zakres pamięci z serwera prosto do jej lokalnej kopii (z wersjonowaniem stron po biletach odpowiedzi); `false` przy błędzie.
    /// Pierwsza faza pobrania okna bez trzymania blokady podczas obiegu po sieci (`GPU_ICD_LAZY_UNLOCK=1`): rozlicza zapisy aplikacji, wysyła `MemRead` (kawałki)
    /// i zwraca bilety z uchwytem odbioru; odpowiedzi odbiera wołający BEZ blokady instancji, a potem wpisuje je przez `finish_mem_read`.
    pub(crate) fn begin_mem_read(&mut self, memory: u64, offset: u64, len: usize) -> Option<(std::sync::Arc<crate::link::Shared>, Vec<(u64, u64, usize)>)> {
        if self.mems.get(&memory).is_some_and(|s| s.lazy.is_some()) {
            if flags().lazy_scan_one {
                self.settle_memory_one(memory);
            } else {
                self.settle_memory();
            }
        }
        self.flush();
        let mut tickets = Vec::new();
        let mut done = 0usize;
        while done < len {
            let n = (len - done).min(MEM_CHUNK);
            self.stats.roundtrips += 1;
            self.stats.memr_bytes += n as u64;
            let (qb, qn) = self.client.queued();
            FETCH_Q_BYTES.fetch_add(qb as u64, std::sync::atomic::Ordering::Relaxed);
            FETCH_Q_ITEMS.fetch_add(qn as u64, std::sync::atomic::Ordering::Relaxed);
            FETCH_Q_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let t = self.client.send_t(&Request::MemRead { memory, offset: offset + done as u64, len: n as u32 }).ok()?;
            tickets.push((t, offset + done as u64, n));
            done += n;
        }
        Some((self.client.shared(), tickets))
    }

    /// Pierwsza faza pobrania kanałem odczytów (`GPU_ICD_READCHAN`): rozlicza zapisy aplikacji do tej pamięci (wysyła je strumieniem sterującym) i zwraca numer ramki,
    /// po której serwer ma czytać (`Link::read_dep`), oraz numer biletu do wersjonowania stron. Bez `flush`: odczyt nie zależy od zaległej partii poleceń.
    pub(crate) fn begin_chan_read(&mut self, memory: u64) -> (u16, u64) {
        if self.mems.get(&memory).is_some_and(|s| s.lazy.is_some()) {
            if flags().lazy_scan_one {
                self.settle_memory_one(memory);
            } else {
                self.settle_memory();
            }
        }
        self.stats.roundtrips += 1;
        (self.client.read_dep(memory), self.client.next_ticket())
    }

    /// Druga faza: wpisuje odebrane dane do kopii pamięci (pod blokadą instancji).
    pub(crate) fn finish_mem_read(&mut self, memory: u64, got: Vec<(u64, u64, Vec<u8>)>) {
        for (ticket, off, d) in got {
            if let Some(s) = self.mems.get_mut(&memory) {
                s.apply_at(off as usize, &d, ticket);
            }
        }
    }

    pub(crate) fn read_mem_into_shadow(&mut self, memory: u64, offset: u64, len: usize) -> bool {
        // Zapisy aplikacji, jeszcze nieprzeskanowane (odroczony skan), leżą w tej samej kopii, do której zaraz wpiszemy dane z serwera: najpierw je
        // wysyłamy, inaczej pobranie okna nadpisałoby je starą zawartością (GPU czytałoby stare argumenty rysowania i zawieszało się).
        if self.mems.get(&memory).is_some_and(|s| s.lazy.is_some()) {
            let t_s = std::time::Instant::now();
            if flags().lazy_scan_one {
                self.settle_memory_one(memory);
            } else {
                self.settle_memory();
            }
            SETTLE_NS[1].fetch_add(t_s.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            SETTLE_BY[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let t_f = std::time::Instant::now();
        self.flush();
        crate::lazymap::FETCH_FLUSH_NS.fetch_add(t_f.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        let mut done = 0usize;
        while done < len {
            let n = (len - done).min(MEM_CHUNK);
            self.stats.roundtrips += 1;
            self.stats.memr_bytes += n as u64;
            let t_c = std::time::Instant::now();
            let (ticket, r) = self.client.call_t(&Request::MemRead { memory, offset: offset + done as u64, len: n as u32 });
            crate::lazymap::FETCH_CALL_NS.fetch_add(t_c.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            match r {
                Ok(Response::Data(d)) if d.len() == n => {
                    if let Some(s) = self.mems.get_mut(&memory) {
                        s.apply_at(offset as usize + done, &d, ticket);
                    }
                }
                _ => {
                    self.lose();
                    return false;
                }
            }
            done += n;
        }
        true
    }

    /// Po zakończonym oczekiwaniu (fence/idle) GPU mogło zapisać odwzorowaną pamięć: dociągamy z serwera tylko zmienione strony.
    /// Bez nowego `vkQueueSubmit` od ostatniego odświeżenia nic nie mogło się zmienić, więc nie pytamy.
    fn read_mapped(&mut self) {
        let t = std::time::Instant::now();
        self.read_mapped_inner();
        self.stats.t_refresh_ns += t.elapsed().as_nanos() as u64;
    }

    /// Po zakończonym oczekiwaniu: pamięci z odczytem leniwym tylko unieważniamy (dane przyjdą przy dotknięciu przez aplikację).
    fn lazy_invalidate(&mut self) {
        let mut n = 0;
        for (id, s) in self.mems.iter() {
            let Some(r) = &s.lazy else { continue };
            if !s.mapped {
                continue;
            }
            // `GPU_ICD_LAZY_XFER_GATE=1`: pamięć z odczytem leniwym to HOST_CACHED, czyli sterty odczytu (D3D12 READBACK: GPU pisze tylko kopiowaniem); gdy zgłoszona praca
            // nie miała poleceń zapisu transferem, nic się w niej nie zmieniło (bufory vkd3d mają użycie ffffffff, więc statycznie tego nie widać).
            // Gdy znamy bufory docelowe kopii (i w pamięci nie ma obrazów), unieważniamy tylko ich zakresy.
            let mut only: Option<Vec<(u64, u64)>> = None;
            if lazy_xfer_gate() {
                if !self.xfer_dirty {
                    LAZY_GATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                }
                if !self.xfer_unknown && !self.gpuw.has_images(*id) {
                    let v = self.gpuw.ranges_written(*id, &self.xfer_written);
                    if v.is_empty() {
                        LAZY_GATED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        continue;
                    }
                    only = Some(v);
                }
            }
            let ranges = match self.gpuw.plan(*id) {
                _ if only.is_some() => only.take().unwrap_or_default(),
                crate::gpuwrite::Plan::Skip => continue,
                crate::gpuwrite::Plan::Whole => vec![(0, r.len() as u64)],
                crate::gpuwrite::Plan::Ranges(v) => v,
            };
            r.invalidate(&ranges);
            r.note_inv_ticket(self.wait_ticket);
            r.prefetch_hot();
            n += 1;
        }
        self.stats.lazy_invalidations += n;
        if lazy_xfer_gate() {
            self.xfer_written.clear();
            self.xfer_unknown = false;
        }
    }

    /// Gorące okna leniwych pamięci (pamięć, [(offset, długość)]) do różnicowego odczytu dołączonego do oczekiwania (`GPU_ICD_HOTDELTA`): okna czytane przy
    /// ≥ 3 prawdziwych błędach stron; razem najwyżej 4 MiB na oczekiwanie (serwer porównuje je z tym, co już wysłał, i odsyła tylko zmienione strony).
    fn hot_requests(&self) -> Vec<(u64, Vec<(usize, usize)>, u64)> {
        let mut out = Vec::new();
        let mut total = 0usize;
        for (id, s) in self.mems.iter() {
            let Some(r) = &s.lazy else { continue };
            if !s.mapped {
                continue;
            }
            let mut wins = Vec::new();
            for (a, l) in r.hot_windows(3, None) {
                if l == 0 || a + l > r.len() || total + l > (4 << 20) {
                    continue;
                }
                total += l;
                wins.push((a, l));
            }
            if !wins.is_empty() {
                out.push((*id, wins, r.epoch()));
            }
        }
        out
    }

    /// Czy pamięć `id` trzeba odświeżyć po oczekiwaniu: bufory deskryptorów pomijamy (GPU ich nie pisze), pamięci pisane tylko transferem odświeżamy,
    /// gdy zgłoszona praca miała polecenia zapisu; co 64. pominięcie jest audytowane, a pamięć przyłapana na zmianie jest odświeżana już zawsze.
    fn needs_refresh(&self, id: u64) -> bool {
        if xfer_audit_bad(id) {
            return true;
        }
        let upload = contract_active() && self.mem_upload.contains(&id);
        let skip = if self.gpuw.descriptor_only(id) || upload { true } else { !self.xfer_dirty && self.gpuw.transfer_only(id) };
        !skip || xfer_audit_pick(id)
    }

    /// Odwzorowane pamięci, które po oczekiwaniu trzeba odświeżyć z serwera (mapowane i dozwolone do odczytu).
    fn refresh_ids(&self) -> Vec<u64> {
        self.mems
            .iter()
            .filter(|(i, s)| s.mapped && s.lazy.is_none() && self.mem_refresh.get(i).copied().unwrap_or(true) && self.gpuw.plan(**i) != crate::gpuwrite::Plan::Skip)
            // Pamięć, do której GPU pisze tylko transferami: bez poleceń transferu w zgłoszonej pracy nic się nie zmieniło.
            .filter(|(i, _)| self.needs_refresh(**i))
            .map(|(i, _)| *i)
            .collect()
    }

    /// Wpisuje odpowiedź `MemReadDelta` do lokalnej kopii pamięci `id`; zwraca `true`, gdy serwer ma jeszcze zmiany do wysłania.
    fn apply_delta(&mut self, id: u64, d: &[u8], ticket: u64) -> bool {
        let Some((more, segs)) = gpu_proto::pagediff::decode_segments(d) else { return false };
        xfer_audit_check(id, !segs.is_empty());
        {
            let mut g = REFRESH_BY_MEM.lock().unwrap_or_else(|e| e.into_inner());
            let e = g.entry(id).or_insert((0, 0, 0));
            e.0 += 1;
            e.1 += u64::from(!segs.is_empty());
            e.2 += segs.iter().map(|(_, b)| b.len() as u64).sum::<u64>();
        }
        for (off, body) in segs {
            self.stats.memr_bytes += body.len() as u64;
            // Kopiujemy do istniejącego bufora (aplikacja trzyma wskaźnik z `vkMapMemory`), z pominięciem stron z nowszą odpowiedzią.
            if let Some(s) = self.mems.get_mut(&id) {
                s.apply_at(off as usize, body, ticket);
            }
        }
        more
    }

    /// Żądanie odświeżenia pamięci `id`: tylko zakresy, które GPU może zapisać, albo cała pamięć, gdy nie wiadomo.
    fn delta_request(&mut self, id: u64) -> Request {
        let plan = self.gpuw.plan(id);
        let size = self.mem_sizes.get(&id).copied().unwrap_or(0);
        if flags().periodic && self.plans_logged.insert(id) {
            eprintln!("[gpu-icd] powód odświeżania pamięci {id:#x}: {}", self.gpuw.describe(id));
            match &plan {
                crate::gpuwrite::Plan::Ranges(r) => eprintln!("[gpu-icd] odświeżanie pamięci {id:#x} ({} MB): {} zakresów, razem {} KB", size >> 20, r.len(), r.iter().map(|x| x.1).sum::<u64>() >> 10),
                p => eprintln!("[gpu-icd] odświeżanie pamięci {id:#x} ({} MB): {p:?}", size >> 20),
            }
        }
        match plan {
            crate::gpuwrite::Plan::Ranges(ranges) => {
                self.stats.refresh_ranged += 1;
                self.stats.refresh_ranged_bytes += ranges.iter().map(|r| r.1).sum::<u64>();
                Request::MemReadDeltaRanges { memory: id, ranges, cached: self.mem_cached.get(&id).copied().unwrap_or(false) }
            }
            _ => {
                self.stats.refresh_whole += 1;
                Request::MemReadDelta { memory: id }
            }
        }
    }

    /// Dociąga resztę zmian pamięci `id`, gdy pierwsza odpowiedź nie zmieściła się w limicie.
    fn drain_delta(&mut self, id: u64) {
        loop {
            self.flush();
            self.stats.roundtrips += 1;
            let req = self.delta_request(id);
            let (ticket, r) = self.client.call_t(&req);
            let Ok(Response::Data(d)) = r else { return };
            if !self.apply_delta(id, &d, ticket) {
                return;
            }
        }
    }

    fn read_mapped_inner(&mut self) {
        if !std::mem::take(&mut self.gpu_dirty) {
            return;
        }
        self.stats.refreshes += 1;
        for id in self.refresh_ids() {
            self.drain_delta(id);
        }
        self.xfer_dirty = false;
    }
}

/// Instancja, do której należy uchwyt dyspozycyjny aplikacji (`None`: nieznany rodzaj albo obiekt bez właściciela).
///
/// # Safety
/// `handle` to wartość uchwytu wydanego przez ten sterownik (wskaźnik na nasz obiekt) albo 0.
pub(crate) unsafe fn instance_of(kind: &str, handle: u64) -> Option<&'static InstanceObj> {
    if handle == 0 {
        return None;
    }
    match kind {
        "VkInstance" => (handle as *const InstanceObj).as_ref(),
        "VkPhysicalDevice" => (*(handle as *const super::PdevObj)).instance.as_ref(),
        "VkDevice" | "VkQueue" | "VkCommandBuffer" => ((*(handle as *const DispObj)).inst as *const InstanceObj).as_ref(),
        _ => None,
    }
}

/// Instancja polecenia: z pierwszego uchwytu dyspozycyjnego, a gdy go nie ma (lub nie ma właściciela), bieżąca.
unsafe fn state_for(cmd: &gpu_proto::meta::CommandMeta, first: u64) -> Option<&'static InstanceObj> {
    let kind = cmd.params().first().map(|p| p.type_name).filter(|k| DISPATCHABLE.contains(k));
    kind.and_then(|k| instance_of(k, first)).or_else(state)
}

/// Instancja dla funkcji wejściowych z uchwytem urządzenia lub kolejki pod ręką.
pub(crate) unsafe fn state_of_device(dev: u64) -> Option<&'static InstanceObj> {
    instance_of("VkDevice", dev).or_else(state)
}

fn state() -> Option<&'static InstanceObj> {
    // SAFETY: wskaźnik ustawia `create_instance` i zeruje `destroy_instance`; obiekt żyje między nimi.
    unsafe { CURRENT.load(std::sync::atomic::Ordering::SeqCst).as_ref() }
}

/// Punkt wejścia ICD dla polecenia o kodzie `OP` (indeks w `COMMANDS`).
///
/// # Safety
/// Wołany przez aplikację/loader z argumentami zgodnymi z sygnaturą polecenia z `vk.xml`.
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn entry<const OP: u16>(a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, x0: f64, x1: f64, x2: f64, x3: f64, x4: f64, x5: f64, x6: f64, x7: f64, s0: u64, s1: u64, s2: u64, s3: u64, s4: u64, s5: u64, s6: u64, s7: u64) -> u64 {
    forward(OP, [a0, a1, a2, a3, a4, a5, s0, s1, s2, s3, s4, s5, s6, s7], [x0, x1, x2, x3, x4, x5, x6, x7])
}

/// Cache wyników `vkGetDescriptorEXT` (klucz = zakodowane żądanie): jeden na proces i NIEZALEŻNY od blokady instancji, bo trafień są miliony
/// i każde brało globalną blokadę tylko po to, żeby zajrzeć do mapy. Czyszczony przy tworzeniu i niszczeniu instancji (uchwyty w kluczach
/// są numerowane od początku dla każdej instancji).
static DESC_CACHE: std::sync::RwLock<Option<std::collections::HashMap<Vec<u8>, Vec<u8>>>> = std::sync::RwLock::new(None);
static DESC_LOCKFREE_SYNTH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DESC_LOCKFREE_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn desc_cache_clear() {
    *DESC_CACHE.write().unwrap_or_else(|e| e.into_inner()) = None;
    *QUERY_CACHE.write().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Zapytania o możliwości karty, które są czystą funkcją żądania (karta serwera się nie zmienia): `vkGetPhysicalDeviceImageFormatProperties2`.
/// Klucz = instancja + zakodowane żądanie, wartość = surowa odpowiedź serwera (kod wyniku i parametry wyjściowe). Rise of the Tomb Raider pytało
/// o formaty 15 tys. razy, po 13 ms czekania w kolejce za odczytami pamięci (205 s na 4 tys. klatek).
static QUERY_CACHE: std::sync::RwLock<Option<std::collections::HashMap<Vec<u8>, Vec<u8>>>> = std::sync::RwLock::new(None);
static QUERY_CACHE_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Trafienie w cache zapytania bez blokady instancji; `None` = brak w cache (zwykła ścieżka).
///
/// # Safety
/// Argumenty muszą pochodzić z wywołania aplikacji zgodnego z sygnaturą polecenia.
unsafe fn query_cache_lockfree(op: u16, cmd: &gpu_proto::meta::CommandMeta, inst: &InstanceObj, ints: &[u64; 14], floats: &[f64; 8]) -> Option<u64> {
    let params = cmd.params();
    let mut slots = vec![0u64; params.len()];
    fill_slots(params, ints, floats, &mut slots);
    let mut e = Encoder::new();
    encode_command(op, slots.as_ptr() as *const u8, &mut e, &IcdCtx).ok()?;
    let mut key = (inst as *const InstanceObj as usize).to_le_bytes().to_vec();
    key.extend_from_slice(&e.finish());
    let reply = QUERY_CACHE.read().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&key)).cloned()?;
    let result = reply.get(..4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))?;
    let mut dec = Decoder::new(reply.get(4..).unwrap_or(&[]));
    if result < 0 || decode_out_params(cmd, slots.as_ptr() as *const u8, &mut dec).is_ok() {
        QUERY_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return Some(result as u32 as u64);
    }
    None
}

fn query_cacheable(name: &str) -> bool {
    // Czyste funkcje żądania: możliwości karty i rozmiary/offsety układów deskryptorów (identyfikator układu jest unikalny w instancji).
    matches!(name, "vkGetPhysicalDeviceImageFormatProperties2" | "vkGetPhysicalDeviceImageFormatProperties2KHR" | "vkGetDescriptorSetLayoutBindingOffsetEXT" | "vkGetDescriptorSetLayoutSizeEXT" | "vkGetPhysicalDeviceSparseImageFormatProperties2" | "vkGetPhysicalDeviceSparseImageFormatProperties2KHR" | "vkGetImageSparseMemoryRequirements" | "vkGetImageSparseMemoryRequirements2" | "vkGetImageSparseMemoryRequirements2KHR")
}

/// Kopiuje zapamiętany deskryptor pod `out`, jeśli jest w cache i ma dokładnie `size` bajtów.
///
/// # Safety
/// `out` musi być zapisywalne na `size` bajtów.
unsafe fn desc_cache_hit(key: &[u8], out: u64, size: u64) -> bool {
    let g = DESC_CACHE.read().unwrap_or_else(|e| e.into_inner());
    match g.as_ref().and_then(|m| m.get(key)) {
        Some(v) if v.len() as u64 == size => {
            std::ptr::copy_nonoverlapping(v.as_ptr(), out as *mut u8, v.len());
            true
        }
        _ => false,
    }
}

/// Ostatnia prawdziwa odpowiedź na zapytanie o deskryptor wg rozmiaru (tylko `GPU_ICD_DIAG_FAKE_DESC=2`).
static LAST_IMG_DESC: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<usize, Vec<u8>>>> = std::sync::LazyLock::new(Default::default);

fn desc_cache_store(key: Vec<u8>, value: Vec<u8>) {
    if value.len() <= 16 && std::env::var_os("GPU_ICD_DIAG_FAKE_DESC").is_some() {
        LAST_IMG_DESC.lock().unwrap_or_else(|e| e.into_inner()).insert(value.len(), value.clone());
    }
    let mut g = DESC_CACHE.write().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(Default::default);
    if m.len() >= DESC_CACHE_MAX_ENTRIES {
        m.clear();
    }
    m.insert(key, value);
}

/// Odpowiedź na `vkGetDescriptorEXT` BEZ blokady instancji: wzór bufora (sprawdzony, `descsynth`) albo trafienie w cache. `None` = zwykła ścieżka.
///
/// # Safety
/// Argumenty muszą pochodzić z wywołania aplikacji (device, pDescriptorInfo, dataSize, pDescriptor).
unsafe fn descriptor_lockfree(op: u16, cmd: &gpu_proto::meta::CommandMeta, ints: &[u64; 14], floats: &[f64; 8]) -> bool {
    let (info, size, out) = (ints[1], ints[2], ints[3]);
    if out == 0 || size > DESC_CACHE_MAX_BYTES || state_for(cmd, ints[0]).is_none() {
        return false;
    }
    if let Some((ty, address, range)) = crate::descsynth::input_of(info as *const u8) {
        if let Some(d) = crate::descsynth::Synth::try_lockfree(ty, size as usize, address, range) {
            std::ptr::copy_nonoverlapping(d.as_ptr(), out as *mut u8, d.len());
            DESC_LOCKFREE_SYNTH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return true;
        }
    }
    if let Some((address, range, format)) = crate::descsynth::texel_input_of(info as *const u8) {
        if let Some(d) = crate::descsynth::TexelSynth::try_lockfree(size as usize, address, range, format) {
            std::ptr::copy_nonoverlapping(d.as_ptr(), out as *mut u8, d.len());
            DESC_LOCKFREE_SYNTH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return true;
        }
    }
    let params = cmd.params();
    let mut slots = [0u64; 8];
    if params.len() > slots.len() {
        return false;
    }
    fill_slots(params, ints, floats, &mut slots);
    let mut e = Encoder::new();
    if encode_command(op, slots.as_ptr() as *const u8, &mut e, &IcdCtx).is_err() {
        return false;
    }
    if desc_cache_hit(&e.finish(), out, size) {
        DESC_LOCKFREE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return true;
    }
    false
}

/// Histogram czasu zapytań z obiegiem po sieci: przedziały górne w ms (1, 2, 5, 10, 20, 50, 100, powyżej), liczniki i największa wartość.
const QLAT_BOUNDS_MS: [u64; 7] = [1, 2, 5, 10, 20, 50, 100];
static QLAT: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];
static QLAT_MAX_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn qlat_record(us: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let i = QLAT_BOUNDS_MS.iter().position(|&b| us < b * 1000).unwrap_or(7);
    QLAT[i].fetch_add(1, Relaxed);
    QLAT_MAX_US.fetch_max(us, Relaxed);
}

fn qlat_report() -> Option<String> {
    use std::sync::atomic::Ordering::Relaxed;
    let c: Vec<u64> = QLAT.iter().map(|a| a.load(Relaxed)).collect();
    let n: u64 = c.iter().sum();
    if n == 0 {
        return None;
    }
    let pct = |q: f64| -> String {
        let target = (n as f64 * q).ceil() as u64;
        let mut acc = 0;
        for (i, v) in c.iter().enumerate() {
            acc += v;
            if acc >= target {
                return if i < 7 { format!("<{} ms", QLAT_BOUNDS_MS[i]) } else { ">100 ms".to_string() };
            }
        }
        ">100 ms".to_string()
    };
    Some(format!("czas zapytań z obiegiem po sieci: {n}x, p50 {}, p95 {}, p99 {}, maks {:.1} ms; przedziały [<1, <2, <5, <10, <20, <50, <100, >=100 ms]: {:?}", pct(0.5), pct(0.95), pct(0.99), QLAT_MAX_US.load(Relaxed) as f64 / 1000.0, c))
}

/// Numer polecenia `vkGetDescriptorEXT` (ustalany raz).
fn descriptor_op() -> u16 {
    static OP: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    *OP.get_or_init(|| gpu_proto::meta::find_command("vkGetDescriptorEXT").map_or(u16::MAX, |(op, _)| op))
}

/// Pomiar blokady instancji: łączny czas oczekiwania na nią, czas trzymania i liczba wejść (widoczne w statystykach).
/// Pokazuje, czy wątki gry czekają jeden na drugiego (np. gdy `vkQueueSubmit` skanuje i wysyła pamięć pod blokadą).
static LOCK_WAIT_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LOCK_HOLD_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LOCK_ENTRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Najdłuższe pojedyncze trzymanie blokady w ns (ogon opóźnień).
static LOCK_HOLD_MAX_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Liczba poleceń obsłużonych szybką ścieżką (bez blokady instancji).
static FAST_COMMANDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Diagnostyka (`GPU_ICD_DIFFSTAT=1`): ile z wysyłanych zapisów pamięci naprawdę różni się od poprzednio wysłanej zawartości tych samych bajtów
/// (potencjał kodowania różnic bajt po bajcie zamiast całych stron). Trzyma kopię poprzedniej zawartości, więc kosztuje pamięć; tylko do pomiarów.
static DIFF_SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DIFF_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DIFF_LINES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DIFF_PREV: std::sync::Mutex<Option<std::collections::HashMap<u64, Vec<u8>>>> = std::sync::Mutex::new(None);
/// Chybienia syntezy deskryptorów tekseli wg (typ, format, powód).
static TEXEL_MISS: std::sync::Mutex<std::collections::BTreeMap<(u32, u32, &str), u64>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Pomiar cache'u po zawartości: okna 4 KiB wysyłane wcześniej GDZIEKOLWIEK (skrót w zbiorze), z tego te, które różnią się od poprzedniej zawartości
/// tego samego miejsca (czyli takie, których różnice bajtowe nie oszczędzą, a cache po zawartości tak), oraz okna zerowe.
static DUP_WINDOWS_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DUP_SEEN_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DUP_SEEN_CHANGED_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DUP_ZERO_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DUP_SEEN: std::sync::Mutex<Option<std::collections::HashSet<u64>>> = std::sync::Mutex::new(None);
const DUP_SEEN_MAX: usize = 4 << 20;

fn diffstat_enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("GPU_ICD_DIFFSTAT").is_some())
}

/// Pomiar kodowania (`GPU_ICD_DUMP_DIR=<katalog>`): zapisuje co 7. wysyłkę zapisu pamięci (surowe bajty, do 192 MB na pamięć) do plików `mem-<uchwyt>.bin`,
/// żeby porównać kodery (LZ4, zstd, ...) offline na prawdziwym ruchu. Tylko do pomiarów.
fn dump_sample(memory: u64, data: &[u8]) {
    use std::io::Write;
    type Dump = (std::path::PathBuf, std::collections::HashMap<u64, (u64, u64)>);
    static STATE: std::sync::Mutex<Option<Dump>> = std::sync::Mutex::new(None);
    const PER_MEM_MAX: u64 = 192 << 20;
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        let Some(dir) = std::env::var_os("GPU_ICD_DUMP_DIR") else { return };
        *g = Some((std::path::PathBuf::from(dir), Default::default()));
    }
    let Some((dir, per)) = g.as_mut() else { return };
    let e = per.entry(memory).or_insert((0, 0));
    e.0 += 1;
    if e.0 % 7 != 1 || e.1 + data.len() as u64 > PER_MEM_MAX {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("mem-{memory:x}.bin"))) {
        if f.write_all(data).is_ok() {
            e.1 += data.len() as u64;
        }
    }
}

/// Pomiar potencjału kodowania względem poprzedniej treści (`GPU_ICD_XORSTAT=1`, tylko diagnostyka): dla stron, których treść na serwerze znamy
/// (`prev_ok`), porównuje rozmiar zstd surowych bajtów z rozmiarem zstd różnicy XOR z poprzednią treścią. Nic nie zmienia w ruchu.
static XOR_RAW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static XOR_ZSTD_RAW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static XOR_ZSTD_XOR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static XOR_ZSTD_PFX: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static XOR_KNOWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn dupstat_enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("GPU_ICD_DUPSTAT").is_some())
}

fn xorstat_enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("GPU_ICD_XORSTAT").is_some())
}

type XorPrev = std::collections::HashMap<u64, (Vec<u8>, Vec<bool>)>;
static XOR_PREV: std::sync::Mutex<Option<XorPrev>> = std::sync::Mutex::new(None);

/// `prev`: własna kopia "ostatnio wysłane w to miejsce" (diagnostyka; domyślny tryb klienta nie trzyma poprzedniej treści).
fn xorstat_note(memory: u64, mem_len: usize, offset: usize, data: &[u8]) {
    use std::sync::atomic::Ordering::Relaxed;
    let mut g = XOR_PREV.lock().unwrap_or_else(|e| e.into_inner());
    let (old, known_pages) = g.get_or_insert_with(Default::default).entry(memory).or_insert_with(|| (vec![0u8; mem_len], vec![false; mem_len.div_ceil(4096)]));
    if offset + data.len() > old.len() {
        return;
    }
    let mut xor = data.to_vec();
    let mut known = 0u64;
    // Strony 4 KiB w całości objęte zapisem i wysłane tu już wcześniej: XOR z poprzednią treścią.
    let first = offset.div_ceil(4096);
    let last = (offset + data.len()) / 4096;
    for page in first..last {
        let at = page * 4096 - offset;
        if known_pages[page] {
            for i in 0..4096 {
                xor[at + i] = data[at + i] ^ old[page * 4096 + i];
            }
            known += 4096;
        }
    }
    XOR_RAW.fetch_add(data.len() as u64, Relaxed);
    XOR_KNOWN.fetch_add(known, Relaxed);
    for chunk in 0..data.len().div_ceil(MEM_CHUNK) {
        let (a, b) = (chunk * MEM_CHUNK, ((chunk + 1) * MEM_CHUNK).min(data.len()));
        XOR_ZSTD_RAW.fetch_add(zstd::bulk::compress(&data[a..b], 1).map_or(b - a, |v| v.len()) as u64, Relaxed);
        XOR_ZSTD_XOR.fetch_add(zstd::bulk::compress(&xor[a..b], 1).map_or(b - a, |v| v.len()) as u64, Relaxed);
        // Poprzednia treść tego samego miejsca jako prefiks słownika zstd (dopasowania w dowolnym przesunięciu, nie tylko bajt w bajt).
        let mut cctx = zstd::zstd_safe::CCtx::create();
        let mut out: Vec<u8> = Vec::with_capacity(zstd::zstd_safe::compress_bound(b - a));
        let ok = cctx.set_parameter(zstd::zstd_safe::CParameter::CompressionLevel(1)).is_ok() && cctx.ref_prefix(&old[offset + a..offset + b]).is_ok();
        let n = if ok { cctx.compress2(&mut out, &data[a..b]).unwrap_or(b - a) } else { b - a };
        XOR_ZSTD_PFX.fetch_add(n as u64, Relaxed);
    }
    old[offset..offset + data.len()].copy_from_slice(data);
    if first < last {
        known_pages[first..last].fill(true);
    }
}

/// (surowo, z tego strony o znanej treści, zstd surowych, zstd po XOR).
pub fn xorstat() -> (u64, u64, u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (XOR_RAW.load(Relaxed), XOR_KNOWN.load(Relaxed), XOR_ZSTD_RAW.load(Relaxed), XOR_ZSTD_XOR.load(Relaxed), XOR_ZSTD_PFX.load(Relaxed))
}

/// Zapis rekordów `[pamięć u64][przesunięcie u64][długość u32][bajty]` kolejnych zapisów (diagnostyka `GPU_ICD_REC_DIR`, do analizy kodowania poza grą): od
/// `GPU_ICD_REC_SKIP`-tego zapisu danej pamięci (domyślnie 400000), do 512 MB na pamięć, tylko pamięci host-cached (flagi 0x7).
fn rec_write(memory: u64, offset: u64, data: &[u8]) {
    use std::io::Write;
    type Rec = (std::path::PathBuf, u64, std::collections::HashMap<u64, (u64, u64)>);
    static STATE: std::sync::Mutex<Option<Rec>> = std::sync::Mutex::new(None);
    const PER_MEM_MAX: u64 = 512 << 20;
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() {
        let Some(dir) = std::env::var_os("GPU_ICD_REC_DIR") else { return };
        let skip = std::env::var("GPU_ICD_REC_SKIP").ok().and_then(|v| v.parse().ok()).unwrap_or(400_000);
        *g = Some((std::path::PathBuf::from(dir), skip, Default::default()));
    }
    let Some((dir, skip, per)) = g.as_mut() else { return };
    let e = per.entry(memory).or_insert((0, 0));
    e.0 += 1;
    if e.0 <= *skip || e.1 + data.len() as u64 > PER_MEM_MAX {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("rec-{memory:x}.bin"))) {
        let mut buf = Vec::with_capacity(20 + data.len());
        buf.extend_from_slice(&memory.to_le_bytes());
        buf.extend_from_slice(&offset.to_le_bytes());
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(data);
        if f.write_all(&buf).is_ok() {
            e.1 += data.len() as u64;
        }
    }
}

fn rec_enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("GPU_ICD_REC_DIR").is_some())
}

fn dump_enabled() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("GPU_ICD_DUMP_DIR").is_some())
}

fn diffstat_note(memory: u64, mem_len: usize, offset: usize, data: &[u8]) {
    use std::sync::atomic::Ordering::Relaxed;
    let mut g = DIFF_PREV.lock().unwrap_or_else(|e| e.into_inner());
    let prev = g.get_or_insert_with(Default::default).entry(memory).or_insert_with(|| vec![0u8; mem_len]);
    let Some(old) = prev.get_mut(offset..offset + data.len()) else { return };
    let (mut bytes, mut lines) = (0u64, 0u64);
    for (o, n) in old.chunks(64).zip(data.chunks(64)) {
        let d = o.iter().zip(n).filter(|(a, b)| a != b).count() as u64;
        bytes += d;
        lines += u64::from(d > 0) * n.len() as u64;
    }
    {
        let mut seen_g = DUP_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let seen = seen_g.get_or_insert_with(Default::default);
        let (mut win, mut dup, mut dup_changed, mut zero) = (0u64, 0u64, 0u64, 0u64);
        for (o, n) in old.chunks(4096).zip(data.chunks(4096)) {
            if n.len() < 4096 {
                break;
            }
            win += 4096;
            if n.iter().all(|&b| b == 0) {
                zero += 4096;
            }
            let h = gpu_proto::pagediff::page_hash(n);
            let known = seen.contains(&h);
            if known {
                dup += 4096;
                if o != n {
                    dup_changed += 4096;
                }
            } else if seen.len() < DUP_SEEN_MAX {
                seen.insert(h);
            }
        }
        DUP_WINDOWS_BYTES.fetch_add(win, Relaxed);
        DUP_SEEN_BYTES.fetch_add(dup, Relaxed);
        DUP_SEEN_CHANGED_BYTES.fetch_add(dup_changed, Relaxed);
        DUP_ZERO_BYTES.fetch_add(zero, Relaxed);
    }
    old.copy_from_slice(data);
    DIFF_SENT.fetch_add(data.len() as u64, Relaxed);
    DIFF_BYTES.fetch_add(bytes, Relaxed);
    DIFF_LINES.fetch_add(lines, Relaxed);
}

static REFRESH_APPLY_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static REFRESH_DRAIN_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static REFRESH_DRAINS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Trzymanie i czekanie na blokadę instancji wg polecenia (indeks = kod polecenia): pokazuje, kto naprawdę zajmuje blokadę.
static HOLD_NS: [std::sync::atomic::AtomicU64; 1024] = [const { std::sync::atomic::AtomicU64::new(0) }; 1024];
static HOLD_N: [std::sync::atomic::AtomicU64; 1024] = [const { std::sync::atomic::AtomicU64::new(0) }; 1024];
static WAIT_NS_BY_OP: [std::sync::atomic::AtomicU64; 1024] = [const { std::sync::atomic::AtomicU64::new(0) }; 1024];

struct HoldTimer(std::time::Instant, u16);

impl Drop for HoldTimer {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        let ns = self.0.elapsed().as_nanos() as u64;
        LOCK_HOLD_NS.fetch_add(ns, Relaxed);
        LOCK_HOLD_MAX_NS.fetch_max(ns, Relaxed);
        if let (Some(a), Some(n)) = (HOLD_NS.get(self.1 as usize), HOLD_N.get(self.1 as usize)) {
            a.fetch_add(ns, Relaxed);
            n.fetch_add(1, Relaxed);
        }
    }
}

/// Ranking poleceń wg łącznego czasu trzymania i czekania na blokadę (top 6): `nazwa wejść ms trzymania / ms czekania`.
pub fn lock_top() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    let mut v: Vec<(usize, u64, u64, u64)> = (0..COMMANDS.len().min(1024)).map(|i| (i, HOLD_N[i].load(Relaxed), HOLD_NS[i].load(Relaxed), WAIT_NS_BY_OP[i].load(Relaxed))).filter(|x| x.1 > 0).collect();
    v.sort_by_key(|x| std::cmp::Reverse(x.2 + x.3));
    v.iter().take(8).map(|(i, n, h, w)| format!("{} {}x trzymanie {}ms czekanie {}ms", COMMANDS[*i].name.trim_start_matches("vk"), n, h / 1_000_000, w / 1_000_000)).collect::<Vec<_>>().join("; ")
}

/// Opis pomiaru blokady do statystyk.
pub fn lock_report() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    format!(
        "blokada instancji: oczekiwanie {:.0} ms, trzymanie {:.0} ms w {} wejściach, najdłuższe trzymanie {:.1} ms, szybka ścieżka {} poleceń, deskryptory bez blokady: lokalnie {}, z cache {}",
        LOCK_WAIT_NS.load(Relaxed) as f64 / 1e6,
        LOCK_HOLD_NS.load(Relaxed) as f64 / 1e6,
        LOCK_ENTRIES.load(Relaxed),
        LOCK_HOLD_MAX_NS.load(Relaxed) as f64 / 1e6,
        FAST_COMMANDS.load(Relaxed),
        DESC_LOCKFREE_SYNTH.load(Relaxed),
        DESC_LOCKFREE_HITS.load(Relaxed)
    )
}

/// Szybka ścieżka poleceń zapisu do bufora poleceń (`vkCmd*`): ponad 99% wejść do sterownika, a globalna blokada instancji była zajęta w ok. 74%
/// czasu (skan pamięci, wysyłka, czekanie na serwer), więc wątek gry stał w kolejce. Polecenia są kodowane do bufora **danego bufora poleceń**
/// (`DispObj::pending`) pod jego własnym mutexem, a do wspólnej partii trafiają przy `vkEndCommandBuffer` (i przy progu rozmiaru).
/// Po tylu bajtach bufor poleceń jest przenoszony do wspólnej partii (żeby nie rósł bez końca między `vkEndCommandBuffer`).
const LOCAL_FLUSH_BYTES: usize = 256 * 1024;

/// Polecenia, które mogą zapisać bufor inaczej niż shaderem: kopie, wypełnienia, aktualizacje, zapisy znaczników, wykonanie buforów wtórnych,
/// przetwarzanie i budowa struktur. Nazwy dobrane z nadmiarem (zbędne oznaczenie kosztuje tylko odświeżenie); znaczniki czasu zapisują do puli
/// zapytań, nie do bufora.
fn xfer_table() -> &'static [bool] {
    static T: std::sync::OnceLock<Vec<bool>> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        COMMANDS
            .iter()
            .map(|c| {
                c.name.starts_with("vkCmd")
                    && !c.name.starts_with("vkCmdWriteTimestamp")
                    && !c.name.starts_with("vkCmdWriteAccelerationStructuresProperties")
                    && ["Copy", "Fill", "Update", "Write", "Execute", "Preprocess", "Build", "Decode", "Encode", "Convert"].iter().any(|k| c.name.contains(k))
            })
            .collect()
    })
}

/// Audyt śledzenia zapisów transferem: co 64. pominięte odświeżenie pamięci tylko-transferowej i tak jest wykonane; niepusta różnica = śledzenie
/// przeoczyło zapis (błąd do zgłoszenia w logu; dane i tak trafiają do pamięci aplikacji).
/// Czas procesora zużyty przez wątki procesu wg nazwy wątku (z /proc/self/task): pokazuje, gdzie klient spędza czas (wątki gry, nasz nadawca, kompresja...).
fn thread_cpu_report() -> String {
    let tick = 100.0; // _SC_CLK_TCK na Linuksie
    let mut by: std::collections::BTreeMap<String, (f64, u32)> = Default::default();
    let mut single: Vec<(f64, String)> = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else { return String::new() };
    for e in dir.flatten() {
        let (Ok(comm), Ok(stat)) = (std::fs::read_to_string(e.path().join("comm")), std::fs::read_to_string(e.path().join("stat"))) else { continue };
        // Pole 2 (nazwa) jest w nawiasach i może zawierać spacje: pola za ostatnim ')' liczone od 3, utime = 14, stime = 15.
        let Some(rest) = stat.rsplit_once(')').map(|x| x.1) else { continue };
        let f: Vec<&str> = rest.split_whitespace().collect();
        let (Some(u), Some(sy)) = (f.get(11).and_then(|v| v.parse::<f64>().ok()), f.get(12).and_then(|v| v.parse::<f64>().ok())) else { continue };
        let acc = by.entry(comm.trim().to_string()).or_insert((0.0, 0));
        acc.0 += (u + sy) / tick;
        acc.1 += 1;
        single.push(((u + sy) / tick, format!("{}#{}", comm.trim(), e.file_name().to_string_lossy())));
    }
    let mut v: Vec<_> = by.into_iter().collect();
    v.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0));
    single.sort_by(|a, b| b.0.total_cmp(&a.0));
    let top: Vec<String> = single.iter().take(8).map(|(t, n)| format!("{n}: {t:.1}")).collect();
    format!("{} | pojedyncze wątki: {}", v.iter().take(10).map(|(n, (t, c))| format!("{n} x{c}: {t:.1}")).collect::<Vec<_>>().join("; "), top.join("; "))
}

/// Czy aplikacja używa vkd3d-proton albo DXVK (`pEngineName` = "vkd3d" / "DXVK").
static ENGINE_VKD3D: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_engine(name: &str) {
    // vkd3d-proton (D3D12) i DXVK (D3D9-11): w obu GPU zapisuje pamięć host-visible tylko w stertach z cache (readback, staging), a pamięć bez cache
    // (UPLOAD / dynamiczne bufory) jest dla GPU tylko do odczytu; poprawność każdej gry sprawdza audyt (patrz `contract_active`).
    // DXVK celowo NIE włącza kontraktu sam: włączony od pierwszej instancji DXVK (start gry) powodował VK_ERROR_DEVICE_LOST przy inicjalizacji swapchaina w TR
    // (przyczyna nieustalona); wcześniej kontrakt włączała dopiero późniejsza instancja vkd3d (sonda), co działało w przebiegach 22-24.
    if name.starts_with("vkd3d") {
        ENGINE_VKD3D.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if flags().periodic {
        eprintln!("[gpu-icd] silnik aplikacji: {name:?}");
    }
}

/// Kontrakt D3D12 aktywny: sterty UPLOAD (host-visible bez cache) nie są zapisywane przez GPU, więc nie wymagają odświeżania po oczekiwaniu, a
/// oczekiwanie na semafor może wrócić do gry przed odpowiedzią serwera, gdy nie ma nic do odświeżenia (patrz `exec_begin`).
fn contract_active() -> bool {
    flags().early_wait.unwrap_or_else(|| ENGINE_VKD3D.load(std::sync::atomic::Ordering::Relaxed))
}

/// Najkrótszy limit czasu `vkWaitSemaphores`, który traktujemy jak oczekiwanie bez limitu (wynik zawsze sukces, błąd wraca odroczony). Krótsze to
/// odpytywania (`timeout` bliski 0), których wynik zależy od serwera.
const EARLY_MIN_TIMEOUT_NS: u64 = 500_000_000;

/// Liczniki oczekiwań na semafor wg przyczyny: [wraca wcześniej, odświeżenia pamięci, odpytywanie (timeout 0), brak kontraktu, krótki limit czasu].
static WAIT_KIND: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

static AUDIT_IDS: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());
static AUDIT_TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AUDIT_BAD: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());
static AUDIT_SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AUDIT_DONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AUDIT_MISS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Odświeżenia pamięci z serwera wg pamięci: (odpowiedzi, z niepustą różnicą, bajty różnic). Pokazuje, które pamięci GPU naprawdę zapisuje.
static REFRESH_BY_MEM: std::sync::Mutex<std::collections::BTreeMap<u64, (u64, u64, u64)>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

fn refresh_by_mem_report() -> String {
    let g = REFRESH_BY_MEM.lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<_> = g.iter().collect();
    v.sort_by_key(|(_, e)| std::cmp::Reverse(e.2));
    v.iter().take(12).map(|(id, (n, ch, b))| format!("{id:#x}: {n} odświeżeń, {ch} z różnicą, {} KB", b >> 10)).collect::<Vec<_>>().join("; ")
}

fn xfer_audit_bad(id: u64) -> bool {
    AUDIT_BAD.lock().unwrap_or_else(|e| e.into_inner()).contains(&id)
}

fn audit_period(done: u64) -> u64 {
    static FIXED: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    if let Some(n) = *FIXED.get_or_init(|| std::env::var("GPU_ICD_AUDIT_EVERY").ok().and_then(|v| v.parse().ok()).filter(|n| *n >= 1)) {
        return n;
    }
    64u64 << (done / 128).min(5)
}

fn xfer_audit_pick(id: u64) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    AUDIT_SKIPPED.fetch_add(1, Relaxed);
    // Okres audytu rośnie z liczbą wykonanych sprawdzeń (co 128 sprawdzeń podwaja się, od 64 do 2048 pominięć): każde sprawdzenie to blokujące oczekiwanie
    // z odświeżeniem (ok. 15 ms), a przy 0 przeoczeń w setkach tysięcy pominięć gęsty audyt kosztował ok. 6 ms z każdej klatki TR. `GPU_ICD_AUDIT_EVERY=n` ustala stały okres.
    let period = audit_period(AUDIT_DONE.load(Relaxed));
    if !AUDIT_TICK.fetch_add(1, Relaxed).is_multiple_of(period) {
        return false;
    }
    let mut g = AUDIT_IDS.lock().unwrap_or_else(|e| e.into_inner());
    if !g.contains(&id) {
        g.push(id);
    }
    true
}

fn xfer_audit_check(id: u64, changed: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let mut g = AUDIT_IDS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(p) = g.iter().position(|x| *x == id) {
        g.swap_remove(p);
        let done = AUDIT_DONE.fetch_add(1, Relaxed) + 1;
        if changed {
            AUDIT_BAD.lock().unwrap_or_else(|e| e.into_inner()).push(id);
            let miss = AUDIT_MISS.fetch_add(1, Relaxed) + 1;
            if miss <= 20 {
                eprintln!("gpu-icd: AUDYT: pamięć {id:#x} zmieniona mimo pominięcia odświeżania (nr {miss} z {done} sprawdzeń); odświeżana już zawsze");
            }
        }
    }
}

/// Audyt śledzenia zapisów transferem: (sprawdzenia, przeoczenia).
pub fn xfer_audit_stats() -> (u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (AUDIT_DONE.load(Relaxed), AUDIT_MISS.load(Relaxed), AUDIT_SKIPPED.load(Relaxed))
}

/// Zapisuje w buforze poleceń, czy ostatnie nagranie mogło zapisać bufor transferem; `Begin`/`Reset` zaczynają od zera.
///
/// # Safety
/// `cb` to uchwyt bufora poleceń (wskaźnik na `DispObj`) albo 0.
unsafe fn note_cb_write(op: u16, name: &str, cb: u64, slots: &[u64]) {
    if cb == 0 {
        return;
    }
    let obj = &*(cb as *const DispObj);
    if matches!(name, "vkBeginCommandBuffer" | "vkResetCommandBuffer") {
        obj.xfer_write.store(false, std::sync::atomic::Ordering::Relaxed);
        obj.xfer_unknown.store(false, std::sync::atomic::Ordering::Relaxed);
        obj.xfer_dst.lock().unwrap_or_else(|e| e.into_inner()).clear();
    } else if xfer_table().get(op as usize).copied().unwrap_or(true) {
        obj.xfer_write.store(true, std::sync::atomic::Ordering::Relaxed);
        if lazy_xfer_gate() {
            match xfer_dst_buffer(name, slots) {
                XferDst::Buffer(b) => {
                    let mut v = obj.xfer_dst.lock().unwrap_or_else(|e| e.into_inner());
                    if !v.contains(&b) {
                        v.push(b);
                    }
                }
                XferDst::None => {}
                XferDst::Unknown => obj.xfer_unknown.store(true, std::sync::atomic::Ordering::Relaxed),
            }
        }
    }
}

enum XferDst {
    Buffer(u64),
    /// Polecenie zapisuje tylko obraz (nie bufor).
    None,
    Unknown,
}

/// Bufor docelowy polecenia zapisu transferem (wg układu parametrów Vulkana). Pamięci z obrazami są i tak unieważniane w całości, więc zapis obrazu nie jest buforem.
///
/// # Safety
/// `slots` to wartości parametrów polecenia; dla wariantów `*2` slot 1 to wskaźnik na strukturę informacyjną.
unsafe fn xfer_dst_buffer(name: &str, slots: &[u64]) -> XferDst {
    use std::ptr::read_unaligned as rd;
    let n = name.trim_end_matches("KHR");
    let at = |i: usize| slots.get(i).copied().filter(|&b| b != 0).map(XferDst::Buffer).unwrap_or(XferDst::Unknown);
    let info = |off: usize| match slots.get(1).copied() {
        Some(p) if p != 0 => match rd((p as *const u8).add(off) as *const u64) {
            0 => XferDst::Unknown,
            b => XferDst::Buffer(b),
        },
        _ => XferDst::Unknown,
    };
    match n {
        "vkCmdCopyBuffer" => at(2),
        "vkCmdFillBuffer" | "vkCmdUpdateBuffer" => at(1),
        "vkCmdCopyImageToBuffer" => at(3),
        "vkCmdCopyQueryPoolResults" => at(4),
        // VkCopyBufferInfo2: dstBuffer @24; VkCopyImageToBufferInfo2: dstBuffer @32.
        "vkCmdCopyBuffer2" => info(24),
        "vkCmdCopyImageToBuffer2" => info(32),
        "vkCmdCopyImage" | "vkCmdCopyImage2" | "vkCmdCopyBufferToImage" | "vkCmdCopyBufferToImage2" | "vkCmdBlitImage" | "vkCmdBlitImage2" | "vkCmdResolveImage" | "vkCmdResolveImage2" => XferDst::None,
        _ => XferDst::Unknown,
    }
}

/// Czy praca zgłoszona `vkQueueSubmit`/`vkQueueSubmit2` mogła zapisać bufor transferem. Wszystko, czego nie umiemy odczytać: tak.
///
/// # Safety
/// `slots` z wywołania aplikacji zgodnego z sygnaturą: wskaźniki i liczniki struktur zgłoszenia muszą być ważne.
unsafe fn submit_may_write(name: &str, slots: &[u64], dsts: &mut Vec<u64>, unknown: &mut bool) -> bool {
    use std::ptr::read_unaligned as rd;
    if slots.len() < 4 || slots[2] == 0 {
        let w = slots.get(1).copied().unwrap_or(1) != 0;
        *unknown |= w;
        return w;
    }
    let (count, infos) = (slots[1] as usize, slots[2] as *const u8);
    if count > 4096 {
        *unknown = true;
        return true;
    }
    let v2 = name.starts_with("vkQueueSubmit2");
    let mut any = false;
    for i in 0..count {
        // VkSubmitInfo (72 B): commandBufferCount @40, pCommandBuffers @48. VkSubmitInfo2 (64 B): commandBufferInfoCount @32, pCommandBufferInfos @40.
        let (base, n, list) = if v2 {
            let b = infos.add(i * 64);
            (b, rd(b.add(32) as *const u32) as usize, rd(b.add(40) as *const u64))
        } else {
            let b = infos.add(i * 72);
            (b, rd(b.add(40) as *const u32) as usize, rd(b.add(48) as *const u64))
        };
        let _ = base;
        if n == 0 {
            continue;
        }
        if list == 0 || n > 4096 {
            *unknown = true;
            return true;
        }
        for k in 0..n {
            // VkCommandBufferSubmitInfo (32 B): commandBuffer @16.
            let cb = if v2 { rd((list as *const u8).add(k * 32 + 16) as *const u64) } else { rd((list as *const u8).add(k * 8) as *const u64) };
            if cb == 0 {
                *unknown = true;
                return true;
            }
            let obj = &*(cb as *const DispObj);
            if obj.xfer_write.load(std::sync::atomic::Ordering::Relaxed) {
                any = true;
                if !lazy_xfer_gate() {
                    return true;
                }
                if obj.xfer_unknown.load(std::sync::atomic::Ordering::Relaxed) {
                    *unknown = true;
                }
                dsts.extend(obj.xfer_dst.lock().unwrap_or_else(|e| e.into_inner()).iter().copied());
            }
        }
    }
    any
}

/// Które polecenia mogą iść szybką ścieżką: `vkCmd*` bez wyniku i bez parametrów wyjściowych, klasy FireAndForget. Żadne z nich nie ma
/// obsługi po nazwie w `exec` (wszystkie wyjątki to `vkCreate*`, `vkAllocate*`, `vkBind*`, `vkQueueSubmit*` itd.).
fn fast_table() -> &'static [bool] {
    static T: std::sync::OnceLock<Vec<bool>> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        COMMANDS
            .iter()
            .map(|c| {
                // `vkBeginCommandBuffer`/`vkResetCommandBuffer` (20 tys. wejść w blokadę i 5 s czekania na nią w benchmarku Rise of the Tomb Raider)
                // trafiają do bufora poleceń tak samo jak `vkCmd*`: zwracają sukces od razu (błąd serwera wraca asynchronicznie jak dotąd), a stare
                // zaległości tego bufora wyrzuca `fast_record`.
                let lifecycle = matches!(c.name, "vkBeginCommandBuffer" | "vkResetCommandBuffer") && std::env::var_os("GPU_ICD_NO_FAST_LIFECYCLE").is_none();
                (lifecycle
                    || (c.class == CmdClass::FireAndForget
                        && c.name.starts_with("vkCmd")
                        // Wykonanie buforów wtórnych zależy od ich zawartości na serwerze: zawsze zwykłą ścieżką (przegląd agy).
                        && c.name != "vkCmdExecuteCommands"
                        && c.ret == Ret::Void))
                    && c.params().first().is_some_and(|p| p.type_name == "VkCommandBuffer" && p.elem == Elem::Handle)
                    && !c.params().iter().any(|p| p.shape == Shape::Pointer && !p.is_const && p.elem != Elem::Handle && p.ptr_depth == 1)
            })
            .collect()
    })
}

/// Zamienia argumenty wejścia ICD na sloty (odwrotność thunka serwera): liczby zmiennoprzecinkowe z rejestrów xmm, reszta z rejestrów całkowitych i stosu.
fn fill_slots(params: &[gpu_proto::meta::MemberMeta], ints: &[u64; 14], floats: &[f64; 8], slots: &mut [u64]) {
    let (mut ii, mut fi) = (0, 0);
    for (k, p) in params.iter().enumerate() {
        slots[k] = match (p.shape, p.elem, p.type_name) {
            (Shape::Value, Elem::Scalar, "float") => {
                fi += 1;
                floats.get(fi - 1).map_or(0, |f| f.to_bits() & 0xFFFF_FFFF)
            }
            (Shape::Value, Elem::Scalar, "double") => {
                fi += 1;
                floats.get(fi - 1).map_or(0, |f| f.to_bits())
            }
            _ => {
                ii += 1;
                ints.get(ii - 1).copied().unwrap_or(0)
            }
        };
    }
}

thread_local! {
    static ENC_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

// Czas i liczba kodowań w szybkiej ścieżce `vkCmd*` (tylko przy `GPU_ICD_STATS=periodic`; zegar kosztuje, więc liczby są górną granicą).
static FAST_ENC_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FAST_ENC_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Koduje polecenie do bufora tego wątku bez blokady. `false` = nie obsłużono (idzie zwykłą ścieżką).
///
/// # Safety
/// Argumenty muszą pochodzić z wywołania aplikacji zgodnego z sygnaturą polecenia.
unsafe fn fast_record(op: u16, cmd: &gpu_proto::meta::CommandMeta, ints: &[u64; 14], floats: &[f64; 8]) -> bool {
    let params = cmd.params();
    let mut slots = [0u64; 32];
    if params.len() > slots.len() || state_for(cmd, ints[0]).is_none() {
        return false;
    }
    fill_slots(params, ints, floats, &mut slots);
    // `vkCmdPushDescriptorSet*`: jak przy `vkUpdateDescriptorSets` (patrz `sanitize_descriptor_writes`) czytamy tylko ten ze wskaźników pImageInfo/pBufferInfo/pTexelBufferView,
    // który odpowiada typowi deskryptora; vkd3d-proton nie zeruje pozostałych, a kodek wysyłał ich śmieci (Shadow of the Tomb Raider: "nieznany uchwyt VkBufferView" przy
    // `vkCmdPushDescriptorSet`, a po nim lawina błędów, bo serwer przerywa dekodowanie całej partii). Kopie zapisów żyją do końca kodowania.
    let mut _push_writes: Vec<u8> = Vec::new();
    let mut _push_info: Vec<u8> = Vec::new();
    match cmd.name {
        "vkCmdPushDescriptorSet" | "vkCmdPushDescriptorSetKHR" if slots[4] != 0 && slots[4] <= 65536 && slots[5] != 0 => {
            _push_writes = sanitize_descriptor_writes(std::slice::from_raw_parts(slots[5] as *const u8, slots[4] as usize * 64));
            slots[5] = _push_writes.as_ptr() as u64;
        }
        // VkPushDescriptorSetInfo: sType @0, pNext @8, stageFlags @16, layout @24, set @32, descriptorWriteCount @36, pDescriptorWrites @40 (48 B).
        "vkCmdPushDescriptorSet2" | "vkCmdPushDescriptorSet2KHR" if slots[1] != 0 => {
            let info = std::slice::from_raw_parts(slots[1] as *const u8, 48);
            let n = u32::from_le_bytes([info[36], info[37], info[38], info[39]]) as usize;
            let w = u64::from_le_bytes(info[40..48].try_into().unwrap_or([0; 8]));
            if n != 0 && n <= 65536 && w != 0 {
                _push_writes = sanitize_descriptor_writes(std::slice::from_raw_parts(w as *const u8, n * 64));
                _push_info = info.to_vec();
                _push_info[40..48].copy_from_slice(&(_push_writes.as_ptr() as u64).to_le_bytes());
                slots[1] = _push_info.as_ptr() as u64;
            }
        }
        _ => {}
    }
    let t_enc = flags().periodic.then(std::time::Instant::now);
    // Bufor kodowania wątku używany ponownie (bez `Encoder::new()` i alokacji przy każdym z dziesiątek milionów poleceń).
    let mut e = Encoder::from_vec(ENC_BUF.with(|b| std::mem::take(&mut *b.borrow_mut())));
    if encode_command(op, slots.as_ptr() as *const u8, &mut e, &IcdCtx).is_err() {
        ENC_BUF.with(|b| *b.borrow_mut() = e.finish());
        return false; // błąd zgłosi zwykła ścieżka (z komunikatem w logu)
    }
    if let Some(t) = t_enc {
        FAST_ENC_NS.fetch_add(t.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        FAST_ENC_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    // Pierwszy parametr każdego `vkCmd*` to bufor poleceń: wskaźnik na nasz `DispObj`.
    let cb = slots[0] as *const DispObj;
    if cb.is_null() {
        ENC_BUF.with(|b| *b.borrow_mut() = e.finish());
        return false;
    }
    // Nowe nagrywanie albo reset: zaległości z przerwanego nagrywania (np. po `vkResetCommandPool`) są śmieciami i nie mogą wyprzedzić `Begin`.
    if matches!(cmd.name, "vkBeginCommandBuffer" | "vkResetCommandBuffer") {
        (*cb).reset();
    }
    note_cb_write(op, cmd.name, slots[0], &slots);
    // SAFETY: uchwyt bufora poleceń to wskaźnik na obiekt ICD żyjący do `vkFreeCommandBuffers`/zniszczenia puli.
    if (*cb).push(e.as_slice()) {
        if let Some(inst) = instance_of("VkCommandBuffer", slots[0]).or_else(state) {
            let mut st = lock_state(inst);
            (*cb).drain_into(&mut st.batch);
            st.stats.commands += 1;
            if st.batch.len() > batch_flush() {
                st.flush();
            }
        }
    }
    ENC_BUF.with(|b| *b.borrow_mut() = e.finish());
    FAST_COMMANDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    true
}

/// Przenosi zebrane polecenia bufora poleceń `cb` do wspólnej partii (pod blokadą stanu), przed `vkEndCommandBuffer` i podobnymi.
///
/// # Safety
/// `cb` musi być zerem albo wskaźnikiem na żywy `DispObj` bufora poleceń.
unsafe fn drain_cb(st: &mut InstState, cb: u64) {
    if cb == 0 {
        return;
    }
    (*(cb as *const DispObj)).drain_into(&mut st.batch);
}

/// Blokada stanu instancji.
pub(crate) fn lock_state(inst: &InstanceObj) -> std::sync::MutexGuard<'_, InstState> {
    let mut g = lock(&inst.state);
    // Polecenia zebrane bez blokady (patrz `cheap_record`) wchodzą do wspólnej partii przed wszystkim, co ten wątek zrobi pod blokadą.
    if inst.pending_len.load(std::sync::atomic::Ordering::Acquire) != 0 {
        let mut p = inst.pending.lock().unwrap_or_else(|e| e.into_inner());
        if !p.is_empty() {
            g.batch.append(&mut p);
            inst.pending_len.store(0, std::sync::atomic::Ordering::Release);
            g.stats.commands += 2;
        }
        drop(p);
        if g.batch.len() > batch_flush() {
            g.flush();
        }
    }
    g
}

/// `vkEndCommandBuffer` i `vkResetCommandPool` bez blokady instancji (`GPU_ICD_LOCKLESS=1`): zebrane polecenia bufora i samo polecenie trafiają do osobnej kolejki,
/// którą następny wchodzący pod blokadę wątek dołącza do partii. Kolejność w obrębie jednego bufora/puli zachowana (jedna kolejka, zewnętrzna synchronizacja aplikacji),
/// a każde polecenie zależne (zgłoszenie, oczekiwanie, zapytanie) wchodzi pod blokadę, czyli dołącza kolejkę przed sobą.
///
/// # Safety
/// Argumenty muszą pochodzić z wywołania aplikacji zgodnego z sygnaturą polecenia.
unsafe fn cheap_record(op: u16, cmd: &gpu_proto::meta::CommandMeta, ints: &[u64; 14], floats: &[f64; 8], inst: &InstanceObj) -> bool {
    let params = cmd.params();
    let mut slots = [0u64; 32];
    if params.len() > slots.len() {
        return false;
    }
    fill_slots(params, ints, floats, &mut slots);
    let mut e = Encoder::new();
    if encode_command(op, slots.as_ptr() as *const u8, &mut e, &IcdCtx).is_err() {
        return false;
    }
    let bytes = e.finish();
    let mut data: Vec<u8> = Vec::new();
    if cmd.name == "vkEndCommandBuffer" {
        if slots[0] == 0 {
            return false;
        }
        data = (*(slots[0] as *const DispObj)).take();
    }
    let mut p = inst.pending.lock().unwrap_or_else(|e| e.into_inner());
    p.extend_from_slice(&data);
    p.extend_from_slice(&bytes);
    let len = p.len();
    inst.pending_len.store(len, std::sync::atomic::Ordering::Release);
    drop(p);
    // Duża kolejka: spróbuj (bez czekania) wziąć blokadę i wysłać, żeby strumień nie czekał do następnego zgłoszenia (jak przy zwykłym przekroczeniu progu partii).
    if len > batch_flush() {
        drop(lock_state(inst));
    }
    true
}

/// Czy wywołanie jest odpytywaniem stanu synchronizacji (semafor czasowy, płotek): pętla bez końca na takim wywołaniu nie pojawia się w
/// watchdogu (każde wywołanie wraca od razu), a silnik gry (REDengine) kończy się własnym watchdogiem po 120 s.
fn spin_op(op: u16) -> bool {
    static SET: std::sync::OnceLock<Vec<bool>> = std::sync::OnceLock::new();
    SET.get_or_init(|| COMMANDS.iter().map(|c| matches!(c.name, "vkWaitSemaphores" | "vkWaitSemaphoresKHR" | "vkGetSemaphoreCounterValue" | "vkGetSemaphoreCounterValueKHR" | "vkGetFenceStatus" | "vkWaitForFences")).collect()).get(op as usize).copied().unwrap_or(false)
}

struct SpinEntry {
    first: std::time::Instant,
    last: std::time::Instant,
    count: u64,
    reported: Option<std::time::Instant>,
}

thread_local! {
    /// Odpytywania z tym samym kluczem (polecenie, uchwyt, wartość, wynik) w tym wątku; wpisy nieoglądane od 5 s są usuwane, więc pętla, która
    /// przeplata kilka różnych wywołań, nadal jest wykrywana.
    static SPIN: std::cell::RefCell<std::collections::HashMap<u64, SpinEntry>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Wykrywa wątek, który ponad 20 s odpytuje ten sam semafor/płotek z tym samym wynikiem (zgubiony sygnał?), i raz na 10 s pisze o nim do logu.
///
/// # Safety
/// `ints` pochodzą z wywołania aplikacji zgodnego z sygnaturą polecenia, `r` to jego wynik.
unsafe fn spin_watch(op: u16, ints: &[u64; 14], r: u64) {
    let name = COMMANDS[op as usize].name;
    let mut h: u64 = op as u64 ^ ((r as u32) as u64) << 20;
    let mut desc = String::new();
    match name {
        "vkWaitSemaphores" | "vkWaitSemaphoresKHR" if ints[1] != 0 => {
            let info = ints[1] as *const u8;
            let n = std::ptr::read_unaligned(info.add(20) as *const u32).min(16) as usize;
            let (sems, vals) = (std::ptr::read_unaligned(info.add(24) as *const u64) as *const u64, std::ptr::read_unaligned(info.add(32) as *const u64) as *const u64);
            for i in 0..n {
                let (sm, v) = (std::ptr::read_unaligned(sems.add(i)), std::ptr::read_unaligned(vals.add(i)));
                h = h.rotate_left(7) ^ sm ^ v.rotate_left(29);
                desc.push_str(&format!(" sem {sm:#x} czeka na {v}"));
            }
        }
        "vkGetSemaphoreCounterValue" | "vkGetSemaphoreCounterValueKHR" if ints[2] != 0 => {
            let v = std::ptr::read_unaligned(ints[2] as *const u64);
            h = h.rotate_left(7) ^ ints[1] ^ v.rotate_left(29);
            desc = format!(" sem {:#x} wartość {v}", ints[1]);
        }
        _ => {
            h = h.rotate_left(7) ^ ints[1] ^ ints[2];
            desc = format!(" uchwyt {:#x}", ints[1]);
        }
    }
    SPIN.with(|c| {
        let mut c = c.borrow_mut();
        let now = std::time::Instant::now();
        if c.len() > 64 {
            c.retain(|_, e| now.duration_since(e.last).as_secs() < 5);
        }
        let e = c.entry(h).or_insert(SpinEntry { first: now, last: now, count: 0, reported: None });
        if now.duration_since(e.last).as_secs() >= 5 {
            *e = SpinEntry { first: now, last: now, count: 0, reported: None };
        }
        e.last = now;
        e.count += 1;
        if now.duration_since(e.first).as_secs() >= 20 && e.count >= 200 && e.reported.is_none_or(|t| now.duration_since(t).as_secs() >= 10) {
            e.reported = Some(now);
            eprintln!("gpu-icd: PĘTLA: wątek {:?} od {} s odpytuje {name} z tym samym wynikiem ({} wywołań, wynik {}){desc}", std::thread::current().id(), now.duration_since(e.first).as_secs(), e.count, r as u32 as i32);
        }
    });
}

unsafe fn forward(op: u16, ints: [u64; 14], floats: [f64; 8]) -> u64 {
    if crate::timeline::recording() {
        let t = std::time::Instant::now();
        let r = forward_untimed(op, ints, floats);
        if let Some(c) = COMMANDS.get(op as usize) {
            crate::timeline::record(c.name, t, std::time::Instant::now());
        }
        return r;
    }
    forward_untimed(op, ints, floats)
}

unsafe fn forward_untimed(op: u16, ints: [u64; 14], floats: [f64; 8]) -> u64 {
    if spin_op(op) {
        let r = forward_inner(op, ints, floats);
        spin_watch(op, &ints, r);
        return r;
    }
    // Tworzenie urządzenia jest rzadkie, a jego niepowodzenie bez śladu w logu zatrzymało Rise of the Tomb Raider: zapisujemy każdy wynik.
    if COMMANDS.get(op as usize).is_some_and(|c| c.name == "vkCreateDevice") {
        let r = forward_inner(op, ints, floats);
        eprintln!("gpu-icd: vkCreateDevice -> {} (wątek {:?})", r as u32 as i32, std::thread::current().id());
        return r;
    }
    forward_inner(op, ints, floats)
}

unsafe fn forward_inner(op: u16, ints: [u64; 14], floats: [f64; 8]) -> u64 {
    let Some(cmd) = COMMANDS.get(op as usize) else { return VK_ERROR_INITIALIZATION_FAILED as u32 as u64 };
    if op == descriptor_op() && descriptor_lockfree(op, cmd, &ints, &floats) {
        return 0;
    }
    if flags().fastpath && fast_table().get(op as usize).copied().unwrap_or(false) && !flags().trace && fast_record(op, cmd, &ints, &floats) {
        return 0;
    }
    let Some(inst) = state_for(cmd, ints[0]) else { return VK_ERROR_INITIALIZATION_FAILED as u32 as u64 };
    if lockless_mode() != 0 && (matches!(cmd.name, "vkEndCommandBuffer") && lockless_mode() != 3 || matches!(cmd.name, "vkResetCommandPool") && lockless_mode() != 2) && cheap_record(op, cmd, &ints, &floats, inst) {
        return 0;
    }
    // Zapytania o możliwości karty z cache nie wchodzą w blokadę instancji (11 tys. wejść i 3,2 s czekania na 1 969 klatek Rise of the Tomb Raider).
    if query_cacheable(cmd.name) {
        if let Some(r) = query_cache_lockfree(op, cmd, inst, &ints, &floats) {
            return r;
        }
    }
    if matches!(cmd.name, "vkWaitSemaphores" | "vkWaitSemaphoresKHR" | "vkWaitForFences") {
        crate::prescan::before_wait();
    }
    crate::watchdog::set(op, crate::watchdog::WAIT_LOCK, 0);
    let _wd = WdGuard;
    let t_lock = std::time::Instant::now();
    let mut st = lock_state(inst);
    crate::watchdog::phase(crate::watchdog::HOLD_LOCK, 0);
    let waited = t_lock.elapsed().as_nanos() as u64;
    crate::timeline::LOCKW.with(|c| c.set(waited / 1000));
    LOCK_WAIT_NS.fetch_add(waited, std::sync::atomic::Ordering::Relaxed);
    if let Some(a) = WAIT_NS_BY_OP.get(op as usize) {
        a.fetch_add(waited, std::sync::atomic::Ordering::Relaxed);
    }
    LOCK_ENTRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut hold = HoldTimer(std::time::Instant::now(), op);
    // DIAGNOSTYKA czułości na blokadę: `GPU_ICD_DIAG_LOCKHOLD_US=<µs>` przytrzymuje blokadę instancji o tyle przy każdym wejściu (aktywne czekanie).
    {
        static HOLD_US: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let us = *HOLD_US.get_or_init(|| std::env::var("GPU_ICD_DIAG_LOCKHOLD_US").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
        // `GPU_ICD_DIAG_LOCKHOLD_ONLY=wait|other`: przytrzymanie tylko przy oczekiwaniach na semafor (wait) albo tylko przy pozostałych poleceniach (other).
        static ONLY: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let only = *ONLY.get_or_init(|| match std::env::var("GPU_ICD_DIAG_LOCKHOLD_ONLY").as_deref() { Ok("wait") => 1, Ok("other") => 2, _ => 0 });
        let is_wait = matches!(cmd.name, "vkWaitSemaphores" | "vkWaitSemaphoresKHR");
        if us > 0 && (only == 0 || (only == 1) == is_wait) {
            let t = std::time::Instant::now();
            while t.elapsed().as_micros() < us as u128 {
                std::hint::spin_loop();
            }
        }
    }
    let fail = |e: i32| -> u64 { e as u32 as u64 };
    if st.device_lost && cmd.ret == Ret::VkResult {
        return fail(VK_ERROR_DEVICE_LOST);
    }
    // Argumenty -> sloty (odwrotność thunka serwera).
    let params = cmd.params();
    let mut slots = vec![0u64; params.len()];
    fill_slots(params, &ints, &floats, &mut slots);
    // `vkUpdateDescriptorSets`: spec każe czytać tylko ten ze wskaźników pImageInfo/pBufferInfo/pTexelBufferView, który odpowiada typowi
    // deskryptora; pozostałe mogą zawierać śmieci (Tellusim/GravityMark ich nie zeruje), a kodek dereferencjonuje każdy niezerowy wskaźnik
    // i wywraca grę (SIGSEGV w `enc_struct`). Kodujemy kopię zapisów z wyzerowanymi nieużywanymi wskaźnikami (pamięć aplikacji zostaje nietknięta).
    let mut _write_scratch: Vec<u8> = Vec::new();
    if cmd.name == "vkUpdateDescriptorSets" && slots.len() >= 3 && slots[1] != 0 && slots[1] <= 65536 && slots[2] != 0 {
        let n = slots[1] as usize;
        _write_scratch = sanitize_descriptor_writes(std::slice::from_raw_parts(slots[2] as *const u8, n * 64));
        slots[2] = _write_scratch.as_ptr() as u64;
    }
    match cmd.name {
        // Zamknięcie nagrywania: wszystko, co ten bufor zebrał, idzie do wspólnej partii PRZED `vkEndCommandBuffer`.
        "vkEndCommandBuffer" => {
            drain_cb(&mut st, slots[0]);
            let gap = flags().eager_push_us;
            if gap > 0 && st.last_push.elapsed().as_micros() as u64 >= gap {
                // Zapisy aplikacji idą przed zebranymi poleceniami (jak przy zgłoszeniu), a łącze pracuje, gdy gra jeszcze nagrywa.
                st.settle_memory();
                SETTLE_BY[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                st.last_push = std::time::Instant::now();
                st.stats.eager_pushes += 1;
            }
        }
        // Początek nowego nagrywania albo reset: zaległości z przerwanego nagrywania (np. po `vkResetCommandPool`) są śmieciami i
        // nie mogą trafić do strumienia przed nowym `Begin` (serwer dostałby `vkCmd*` dla bufora, który nie nagrywa).
        "vkBeginCommandBuffer" | "vkResetCommandBuffer" if slots[0] != 0 => {
            note_cb_write(op, cmd.name, slots[0], &slots);
            drop((*(slots[0] as *const DispObj)).take())
        }
        // Każde inne `vkCmd*`, które nie poszło szybką ścieżką, wchodzi do wspólnej partii natychmiast, więc zaległe polecenia TEGO bufora
        // muszą je poprzedzić (kolejność nagrywania w obrębie bufora).
        n if n.starts_with("vkCmd") && slots[0] != 0 && params.first().is_some_and(|p| p.type_name == "VkCommandBuffer") => {
            note_cb_write(op, cmd.name, slots[0], &slots);
            drain_cb(&mut st, slots[0])
        }
        _ => {}
    }
    if cmd.name == "vkCreateGraphicsPipelines" && flags().trace {
        for i in 0..slots.get(2).copied().unwrap_or(0).min(8) as usize {
            let info = (slots[3] as *const u8).add(i * 144);
            trace_text(&format!("  pipeline[{i}] app: {}", gpu_proto::debug::describe_graphics_pipeline_info(info)));
        }
    }
    let t0 = std::time::Instant::now();
    let rt0 = st.stats.roundtrips;
    // Blokujące oczekiwania (`vkWaitSemaphores`, `vkWaitForFences`) wysyłamy do serwera w krótkich odcinkach (1 -> 4 ms) i powtarzamy do upływu
    // limitu aplikacji. Serwer wykonuje żądania po kolei, więc długie oczekiwanie blokowałoby przetwarzanie kolejnych żądań, w tym zgłoszenia pracy,
    // na którą to oczekiwanie czeka (vkd3d czeka na wartość semafora, którą inny wątek zgłosi dopiero potem): zablokowany strumień, gra stoi do
    // upływu limitu (do 16 s z blokadą w ręku), a silnik gry kończy się własnym watchdogiem po 120 s.
    let wait_idx = if flags().slice_wait && matches!(cmd.name, "vkWaitSemaphores" | "vkWaitSemaphoresKHR" | "vkWaitForFences") { params.iter().position(|p| p.name == "timeout") } else { None };
    let wait_total = wait_idx.map(|i| slots[i]);
    let wait_start = std::time::Instant::now();
    // Odcinek oczekiwania: start i sufit w µs (`GPU_ICD_WAIT_SLICE_US`, `GPU_ICD_WAIT_SLICE_MAX_US`; domyślnie 1000 i 4000). Krótszy odcinek skraca czas, w którym
    // wątek wykonujący serwera stoi na oczekiwaniu i nie obsługuje kolejnych żądań (zapytania czekają za nim), kosztem większej liczby obiegów.
    static SLICES: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    let (slice_start, slice_max) = *SLICES.get_or_init(|| {
        let g = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok()).filter(|v| (50..=100_000).contains(v)).unwrap_or(d) * 1000;
        (g("GPU_ICD_WAIT_SLICE_US", 1000), g("GPU_ICD_WAIT_SLICE_MAX_US", 4000))
    });
    let mut slice_ns: u64 = slice_start;
    let r = loop {
        if let (Some(i), Some(total)) = (wait_idx, wait_total) {
            let elapsed = wait_start.elapsed().as_nanos() as u64;
            let remaining = if total == u64::MAX { u64::MAX } else { total.saturating_sub(elapsed) };
            slots[i] = if total == 0 { 0 } else { remaining.min(slice_ns) };
        }
        let t_ph0 = std::time::Instant::now();
        let mut chan_retry = false;
        let step = {
            ALLOW_CHAN.with(|c| c.set(true));
            let s = exec_begin(&mut st, op, &mut slots, false);
            ALLOW_CHAN.with(|c| c.set(false));
            s
        };
        let r = match step {
            Step::Done(v) => v,
            Step::Pending(p) if flags().locked_wait => {
                let resp = p.receive();
                exec_finish(&mut st, p, resp)
            }
            Step::Pending(p) => {
                // Czekamy na odpowiedź serwera BEZ blokady instancji: pozostałe wątki gry nagrywają, zgłaszają i pytają w tym czasie.
                // Wykonanie u serwera i tak jest sekwencyjne, a odpowiedzi odbieramy w kolejności biletów (patrz `link`).
                drop(hold);
                drop(st);
                let t_ph1 = std::time::Instant::now();
                crate::watchdog::phase(crate::watchdog::WAIT_REPLY, p.base);
                let resp = p.receive();
                // DIAGNOSTYKA łańcucha zależności: `GPU_ICD_DIAG_WAITDELAY_US=<µs>` opóźnia (bez blokady) powrót z blokującego oczekiwania na semafor.
                {
                    static D: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
                    let us = *D.get_or_init(|| std::env::var("GPU_ICD_DIAG_WAITDELAY_US").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
                    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
                    let name = NAME.get_or_init(|| std::env::var("GPU_ICD_DIAG_DELAY_CMD").unwrap_or_else(|_| "vkWaitSemaphores".into()));
                    if us > 0 && cmd.name.starts_with(name.as_str()) {
                        let t = std::time::Instant::now();
                        while t.elapsed().as_micros() < us as u128 {
                            std::hint::spin_loop();
                        }
                    }
                }
                let t_ph2 = std::time::Instant::now();
                crate::watchdog::phase(crate::watchdog::WAIT_LOCK_FINISH, p.base);
                let t_lock = std::time::Instant::now();
                st = lock_state(inst);
                crate::timeline::RECVW.with(|c| c.set(c.get() + (t_ph2 - t_ph1).as_micros() as u64));
                crate::timeline::RELOCKW.with(|c| c.set(c.get() + t_lock.elapsed().as_micros() as u64));
                crate::watchdog::phase(crate::watchdog::HOLD_LOCK, p.base);
                LOCK_WAIT_NS.fetch_add(t_lock.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
                LOCK_ENTRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                hold = HoldTimer(std::time::Instant::now(), op);
                let t_ph3 = std::time::Instant::now();
                if resp.retry {
                    // Kanał odczytów odmówił: to samo polecenie jeszcze raz, zwykłą drogą (strumień sterujący).
                    CHAN_RETRY.with(|c| c.set(true));
                    chan_retry = true;
                    drop(p);
                    0
                } else {
                let rr = exec_finish(&mut st, p, resp);
                if cmd.name.starts_with("vkWaitSemaphores") {
                    use std::sync::atomic::Ordering::Relaxed;
                    PH_BEGIN_NS.fetch_add((t_ph1 - t_ph0).as_nanos() as u64, Relaxed);
                    PH_RECV_NS.fetch_add((t_ph2 - t_ph1).as_nanos() as u64, Relaxed);
                    PH_FINLOCK_NS.fetch_add((t_ph3 - t_ph2).as_nanos() as u64, Relaxed);
                    PH_FINISH_NS.fetch_add(t_ph3.elapsed().as_nanos() as u64, Relaxed);
                    PH_ITERS.fetch_add(1, Relaxed);
                    if rr as u32 as i32 == 2 {
                        PH_TIMEOUTS.fetch_add(1, Relaxed);
                    }
                }
                rr
                }
            }
        };
        if chan_retry {
            continue;
        }
        // Odcinek upłynął bez spełnienia warunku (VK_TIMEOUT = 2), a limit aplikacji jeszcze nie: odpuszczamy blokadę na chwilę i pytamy ponownie.
        let timed_out = r as u32 as i32 == 2;
        let more = match (wait_idx, wait_total) {
            (Some(_), Some(total)) => total != 0 && (total == u64::MAX || (wait_start.elapsed().as_nanos() as u64) < total),
            _ => false,
        };
        if !(timed_out && more) {
            break r;
        }
        drop(hold);
        drop(st);
        std::thread::sleep(std::time::Duration::from_micros(50));
        st = lock_state(inst);
        hold = HoldTimer(std::time::Instant::now(), op);
        slice_ns = (slice_ns * 2).min(slice_max);
    };
    let _ = &hold;
    // Rozkład czasu zapytań z obiegiem po sieci (bez oczekiwań i prezentacji): punkt odniesienia dla zmian kolejki wysyłki (patrz docs/DESIGN-bulk-channel.md).
    if st.stats.roundtrips > rt0 && !matches!(cmd.name, "vkWaitSemaphores" | "vkWaitSemaphoresKHR" | "vkWaitForFences" | "vkQueueWaitIdle" | "vkDeviceWaitIdle" | "vkQueuePresentKHR") {
        qlat_record(t0.elapsed().as_micros() as u64);
    }
    if flags().periodic && st.stats.roundtrips > rt0 {
        crate::timeline::blocked(cmd.name, t0.elapsed().as_micros() as u64);
    }
    trace(cmd.name, r, t0.elapsed().as_micros());
    periodic_stats(&st.stats);
    r
}

/// Kopia tablicy `VkWriteDescriptorSet` (64 B każdy) z wyzerowanymi wskaźnikami, których typ deskryptora nie używa (patrz `forward`).
fn sanitize_descriptor_writes(src: &[u8]) -> Vec<u8> {
    let mut out = src.to_vec();
    for w in out.as_chunks_mut::<64>().0 {
        let ty = u32::from_le_bytes([w[36], w[37], w[38], w[39]]);
        // VkWriteDescriptorSet: pImageInfo @40, pBufferInfo @48, pTexelBufferView @56.
        let (keep_image, keep_buffer, keep_texel) = match ty {
            0..=3 | 10 => (true, false, false),
            4 | 5 => (false, false, true),
            6..=9 => (false, true, false),
            _ => (true, true, true), // typy z rozszerzeń (inline uniform block, struktury przyspieszenia): wskaźniki bez zmian
        };
        for (keep, at) in [(keep_image, 40usize), (keep_buffer, 48), (keep_texel, 56)] {
            if !keep {
                w[at..at + 8].fill(0);
            }
        }
    }
    out
}

/// Zapamiętuje, co przypisano do pamięci (bufory: zakres i użycie; obrazy: cała pamięć), żeby po oczekiwaniu odświeżać tylko to,
/// co GPU może zapisać (patrz `gpuwrite`).
/// SAFETY: `slots` pochodzi z wywołania aplikacji: wskaźniki `pBindInfos` muszą być ważne dla `bindInfoCount` elementów.
unsafe fn note_memory_binding(st: &mut InstState, name: &str, slots: &[u64]) {
    match name {
        // vkBindBufferMemory(device, buffer, memory, memoryOffset)
        "vkBindBufferMemory" if slots.len() >= 4 => st.gpuw.bind_buffer(slots[2], slots[1], slots[3]),
        "vkBindImageMemory" if slots.len() >= 3 => st.gpuw.bind_image(slots[2]),
        // VkBindBufferMemoryInfo / VkBindImageMemoryInfo: sType, pNext, zasób@16, pamięć@24, offset@32 (40 B).
        "vkBindBufferMemory2" | "vkBindBufferMemory2KHR" | "vkBindImageMemory2" | "vkBindImageMemory2KHR" if slots.len() >= 3 && slots[2] != 0 => {
            let buffers = name.starts_with("vkBindBuffer");
            for i in 0..slots[1] as usize {
                let base = (slots[2] as *const u8).add(i * 40);
                let resource = std::ptr::read_unaligned(base.add(16) as *const u64);
                let memory = std::ptr::read_unaligned(base.add(24) as *const u64);
                let offset = std::ptr::read_unaligned(base.add(32) as *const u64);
                if buffers {
                    st.gpuw.bind_buffer(memory, resource, offset);
                } else {
                    st.gpuw.bind_image(memory);
                }
            }
        }
        _ => {}
    }
}

/// Co 5 s (przy `GPU_ICD_DEBUG`) wypisuje liczniki sieci do logu: pokazuje, czy ładowanie ogranicza przepustowość pamięci.
fn periodic_stats(stats: &Stats) {
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    if !flags().periodic {
        return;
    }
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if last.is_none_or(|t| now.duration_since(t).as_secs() >= 5) {
        *last = Some(now);
        eprintln!("[gpu-icd] {}", stats.report());
        eprintln!("[gpu-icd] obiegi wg poleceń: {}", stats.top_roundtrips());
        eprintln!("[gpu-icd] opóźnienie ukończenia zgłoszeń (submit -> semafor): {}", submit_latency_report());
        eprintln!("[gpu-icd] zablokowane wątki (wątek/polecenie): {}", crate::timeline::blocked_report(14));
        {
            use std::sync::atomic::Ordering::Relaxed;
            eprintln!("[gpu-icd] skany pamięci wg przyczyny [flush, odczyt leniwy, EndCommandBuffer, G1, obieg synchroniczny]: {:?}", SETTLE_BY.iter().map(|c| c.load(Relaxed)).collect::<Vec<_>>());
            eprintln!("[gpu-icd] czas skanów wg przyczyny w ms [flush, odczyt leniwy, EndCommandBuffer, G1, obieg synchroniczny]: {:?}", SETTLE_NS.iter().map(|c| c.load(Relaxed) / 1_000_000).collect::<Vec<_>>());
        }
        {
            use std::sync::atomic::Ordering::Relaxed;
            let (n, ns) = (crate::lazymap::FAULTS_FETCHED.load(Relaxed).max(1), crate::lazymap::FETCH_NS.load(Relaxed));
            eprintln!("[gpu-icd] pobrania leniwe: {} razy, łączny czas {} ms (śr {} µs na pobranie), bajtów {} MB", n, ns / 1_000_000, ns / 1000 / n, crate::lazymap::FETCHED_BYTES.load(Relaxed) >> 20);
            eprintln!("[gpu-icd] błędy stron: po obsłużeniu czekał następny {} razy z {}", crate::lazymap::FAULT_BACKLOG.load(Relaxed), crate::lazymap::FAULTS.load(Relaxed));
            eprintln!("[gpu-icd] pod blokadą w oczekiwaniach: unieważnienie leniwych pamięci {} ms, wpisanie i odwzorowanie gorących okien {} ms", INV_NS.load(Relaxed) / 1_000_000, HOT_APPLY_NS.load(Relaxed) / 1_000_000);
            eprintln!("[gpu-icd] gorące okna dołączone do oczekiwań: {} okien, {} MB; pominięte (odpowiedź niekompletna {}, nowa praca w międzyczasie {})", HOT_PUSHED.load(Relaxed), HOT_PUSHED_BYTES.load(Relaxed) >> 20, HOT_SKIP_MORE.load(Relaxed), HOT_SKIP_GEN.load(Relaxed));
            let qn = FETCH_Q_N.load(Relaxed).max(1);
            eprintln!("[gpu-icd] kolejka nadawcza przed odczytem leniwym: średnio {} KB w {:.1} partiach ({} odczytów)", FETCH_Q_BYTES.load(Relaxed) / qn / 1024, FETCH_Q_ITEMS.load(Relaxed) as f64 / qn as f64, qn);
            eprintln!("[gpu-icd] kanał odczytów: {} odczytów, średnio {} µs, ucieczek do strumienia sterującego {}", crate::readchan::READS.load(Relaxed), crate::readchan::READ_NS.load(Relaxed) / 1000 / crate::readchan::READS.load(Relaxed).max(1), crate::readchan::FALLBACKS.load(Relaxed));
            {
                let mut v = RT_BY_NAME.lock().unwrap_or_else(|e| e.into_inner()).clone();
                v.sort_by(|a, b| b.1.cmp(&a.1));
                let top: Vec<String> = v.iter().take(14).map(|(n, c)| format!("{} {}x", n.trim_start_matches("vk"), c)).collect();
                eprintln!("[gpu-icd] obiegi po sieci wg polecenia: {}", top.join("; "));
            }
            eprintln!("[gpu-icd] skan przed zapytaniem: z niepustą partią {} ({} µs śr.), z pustą partią {} ({} µs śr.)", SCAN_Q[0].load(Relaxed), SCAN_Q_NS[0].load(Relaxed)/1000/SCAN_Q[0].load(Relaxed).max(1), SCAN_Q[1].load(Relaxed), SCAN_Q_NS[1].load(Relaxed)/1000/SCAN_Q[1].load(Relaxed).max(1));
            eprintln!("[gpu-icd] kanał odczytów, zapytania o deskryptory: {} zapytań, średnio {} µs (w tym czekanie na połączenie {} µs), powrotów do strumienia sterującego {}", crate::readchan::QUERIES.load(Relaxed), crate::readchan::QUERY_NS.load(Relaxed) / 1000 / crate::readchan::QUERIES.load(Relaxed).max(1), crate::readchan::QUERY_LOCK_NS.load(Relaxed) / 1000 / crate::readchan::QUERIES.load(Relaxed).max(1), crate::readchan::QUERY_FALLBACKS.load(Relaxed));
            {
                let n = crate::link::RECV_N.load(Relaxed).max(1);
                eprintln!("[gpu-icd] odbiór odpowiedzi: {} odbiorów, średnio czekanie na swoją kolej {} µs, samo odczytanie ramki {} µs", n, crate::link::TURN_WAIT_NS.load(Relaxed) / 1000 / n, crate::link::READ_ONE_NS.load(Relaxed) / 1000 / n);
            }
            {
                let n = PH_ITERS.load(Relaxed).max(1);
                eprintln!("[gpu-icd] blokujące oczekiwanie (jedna iteracja, {} razy, w tym {} z kodem VK_TIMEOUT): exec_begin pod blokadą {} µs, odbiór odpowiedzi {} µs, czekanie na blokadę przy wykończeniu {} µs, wykończenie {} µs", n, PH_TIMEOUTS.load(Relaxed), PH_BEGIN_NS.load(Relaxed) / 1000 / n, PH_RECV_NS.load(Relaxed) / 1000 / n, PH_FINLOCK_NS.load(Relaxed) / 1000 / n, PH_FINISH_NS.load(Relaxed) / 1000 / n);
            }
            eprintln!("[gpu-icd] strojenie: {}", crate::tuner::report());
            eprintln!("[gpu-icd] blokujące oczekiwania wg wątku: {}", wait_by_thread_report());
            eprintln!("[gpu-icd] pominięte unieważnienia (bramka transferów): {}", LAZY_GATED.load(Relaxed));
            eprintln!("[gpu-icd] pobrania z wyprzedzeniem: {} okien, czas {} ms", crate::lazymap::PREFETCHED.load(Relaxed), crate::lazymap::PREFETCH_NS.load(Relaxed) / 1_000_000);
            eprintln!("[gpu-icd] pobrania leniwe: czekanie na blokadę instancji {} ms, praca pod blokadą (skan + obieg) {} ms, w tym flush {} ms i samo wywołanie MemRead {} ms", crate::lazymap::FETCH_LOCK_NS.load(Relaxed) / 1_000_000, crate::lazymap::FETCH_WORK_NS.load(Relaxed) / 1_000_000, crate::lazymap::FETCH_FLUSH_NS.load(Relaxed) / 1_000_000, crate::lazymap::FETCH_CALL_NS.load(Relaxed) / 1_000_000);
        }
        if flags().sem_cache {
            use std::sync::atomic::Ordering::Relaxed;
            eprintln!("[gpu-icd] licznik semaforów (G3): lokalnie {}, odświeżeń w tle {}, blokująco do serwera {}", SEM_LOCAL.load(Relaxed), SEM_REFRESH.load(Relaxed), SEM_SYNC.load(Relaxed));
        }
        if flags().desc_prefetch {
            use std::sync::atomic::Ordering::Relaxed;
            eprintln!("[gpu-icd] spekulacyjne deskryptory obrazów (G1): wysłano {}, wpisano do cache {}, pominięto (limit w locie) {}; chybienia typu 2/3 wg przyczyny [widok nieznany, inny kształt, ten sam kształt, sampler≠0, nowy kształt]: {:?}; kształtów {}", PREFETCH_SENT.load(Relaxed), PREFETCH_DONE.load(Relaxed), PREFETCH_SKIPPED.load(Relaxed), PREFETCH_MISS_WHY.iter().map(|c| c.load(Relaxed)).collect::<Vec<_>>(), 0);
        }
        let (n, q, r) = crate::link::wait_split();
        eprintln!("[gpu-icd] odświeżenia pamięci wg pamięci (GPU zapisało): {}", refresh_by_mem_report());
        eprintln!("[gpu-icd] wątek wysyłki: czekanie na kompresję {} ms, zapis do gniazda {} ms", crate::link::SEND_JOB_WAIT_NS.load(std::sync::atomic::Ordering::Relaxed) / 1_000_000, crate::link::SEND_WRITE_NS.load(std::sync::atomic::Ordering::Relaxed) / 1_000_000);
        eprintln!("[gpu-icd] czas CPU wątków procesu (s, wg nazwy): {}", thread_cpu_report());
        let (ad, am, asx) = xfer_audit_stats();
        if xorstat_enabled() {
            let (r, k, z, x, pf) = xorstat();
            eprintln!("[gpu-icd] XORSTAT: surowo {} MB, strony o znanej treści {} MB, zstd surowych {} MB, zstd po XOR {} MB, zstd z prefiksem poprzedniej treści {} MB", r >> 20, k >> 20, z >> 20, x >> 20, pf >> 20);
        }
        eprintln!("[gpu-icd] audyt pominiętych odświeżeń pamięci: {asx} pominięć, {ad} sprawdzeń, {am} przeoczeń; wypchnięć przy End: {}; zapisy pamięci scalone: {} ramek z {} fragmentów; oczekiwania zwrócone wcześniej: {} (odebrane odroczone odpowiedzi {}); wysyłka różnic: księgowość {} ms, grupa {} ms (kopie lustra w wątkach {} ms, surowa kopia pod blokadą {} ms); pod blokadą: settle_memory {} ms, wysłanie poleceń {} ms", stats.eager_pushes, stats.mem_groups, stats.mem_group_parts, stats.early_waits, crate::link::DEFERRED_DONE.load(std::sync::atomic::Ordering::Relaxed), stats.t_note_ns / 1_000_000, stats.t_group_ns / 1_000_000, crate::link::GROUP_COPY_NS.load(std::sync::atomic::Ordering::Relaxed) / 1_000_000, crate::link::GROUP_MIRROR_NS.load(std::sync::atomic::Ordering::Relaxed) / 1_000_000, stats.t_settle_ns / 1_000_000, stats.t_cmdsend_ns / 1_000_000);
        {
            use std::sync::atomic::Ordering::Relaxed;
            let c = crate::memtrack::SCAN_CALLS.load(Relaxed).max(1);
            eprintln!("[gpu-icd] skany zbiorcze: {c}, na skan średnio {} przedziałów, {} stron skanowanych, {} zakresów, {} stron zapisanych", crate::memtrack::SCAN_EXTENTS.load(Relaxed) / c, crate::memtrack::SCAN_PAGES.load(Relaxed) / c, crate::memtrack::SCAN_RANGES.load(Relaxed) / c, crate::memtrack::SCAN_DIRTY_PAGES.load(Relaxed) / c);
        }
        {
            use std::sync::atomic::Ordering::Relaxed;
            let (io_ns, io_n) = (crate::memtrack::IOCTL_NS.load(Relaxed), crate::memtrack::IOCTL_CALLS.load(Relaxed));
            eprintln!("[gpu-icd] rozbicie skanu: take_dirty_all {:.0} ms (w tym ioctl PAGEMAP_SCAN {:.0} ms w {} wywołaniach, {:.0} µs/wywołanie), przetwarzanie pamięci {:.0} ms w {} wejściach ({:.0} µs/wejście)",
                stats.t_scan_bulk_ns as f64 / 1e6, io_ns as f64 / 1e6, io_n, io_ns as f64 / 1e3 / io_n.max(1) as f64,
                stats.t_scan_mem_ns as f64 / 1e6, stats.scan_mem_n, stats.t_scan_mem_ns as f64 / 1e3 / stats.scan_mem_n.max(1) as f64);
            eprintln!("[gpu-icd] kodowanie vkCmd* (szybka ścieżka): {} poleceń, {:.0} ms łącznie, {:.2} µs/polecenie", FAST_ENC_N.load(Relaxed), FAST_ENC_NS.load(Relaxed) as f64 / 1e6, FAST_ENC_NS.load(Relaxed) as f64 / 1e3 / FAST_ENC_N.load(Relaxed).max(1) as f64);
            eprintln!("[gpu-icd] ioctl PAGEMAP_SCAN: średnio {:.1} KiB zakresu i {:.2} regionów na wywołanie", crate::memtrack::IOCTL_BYTES.load(Relaxed) as f64 / 1024.0 / io_n.max(1) as f64, crate::memtrack::IOCTL_REGIONS.load(Relaxed) as f64 / io_n.max(1) as f64);
        }
        {
            use std::sync::atomic::Ordering::Relaxed as R;
            let (h, m, c) = (crate::prescan::HITS.load(R), crate::prescan::MISSES.load(R), crate::prescan::COALESCED.load(R));
            if h + m + c > 0 {
                eprintln!("[gpu-icd] skan poza blokadą: {h} oczekiwań bez skanu pod blokadą, {m} z pełnym skanem (zgłoszenie w trakcie), {c} połączonych; czas skanów poza blokadą {} ms", crate::prescan::SCAN_NS.load(R) / 1_000_000);
            }
        }
        if let Some(r) = crate::memtrack::scan_report() {
            eprintln!("[gpu-icd] {r}");
        }
        if let Some(r) = crate::memtrack::block_report() {
            eprintln!("[gpu-icd] {r}");
        }
        if let Some(r) = crate::memtrack::hotcold_report() {
            eprintln!("[gpu-icd] {r}");
        }
        {
            use std::sync::atomic::Ordering::Relaxed;
            eprintln!("[gpu-icd] oczekiwania na semafor wg przyczyny: wracają wcześniej {}, z odświeżeniem pamięci {}, odpytywanie (limit 0) {}, krótki limit czasu {}, bez kontraktu {}", WAIT_KIND[0].load(Relaxed), WAIT_KIND[1].load(Relaxed), WAIT_KIND[2].load(Relaxed), WAIT_KIND[4].load(Relaxed), WAIT_KIND[3].load(Relaxed));
        }
        eprintln!("[gpu-icd] żądania z odpowiedzią: {n}x, średnio kolejka+zapis do gniazda {q} µs, od zapisu do odpowiedzi {r} µs");
        if let Some(h) = qlat_report() {
            eprintln!("[gpu-icd] {h}");
        }
        eprintln!("[gpu-icd] wysyłki pamięci wg obiektów: {}", stats.top_uploads());
        if stats.lazy_memories > 0 {
            use std::sync::atomic::Ordering::Relaxed;
            eprintln!("[gpu-icd] odczyt leniwy: pamięci {}, unieważnienia {}, błędy stron {} (z pobraniem {}, {} KB), przekroczenia czasu {}", stats.lazy_memories, stats.lazy_invalidations, crate::lazymap::FAULTS.load(Relaxed), crate::lazymap::FAULTS_FETCHED.load(Relaxed), crate::lazymap::FETCHED_BYTES.load(Relaxed) / 1024, crate::lazymap::FETCH_TIMEOUTS.load(Relaxed));
        }
        {
            let g = TEXEL_MISS.lock().unwrap_or_else(|e| e.into_inner());
            if !g.is_empty() {
                let mut v: Vec<_> = g.iter().collect();
                v.sort_by_key(|x| std::cmp::Reverse(*x.1));
                eprintln!("[gpu-icd] chybienia syntezy tekseli (typ, format, powód): {}", v.iter().take(8).map(|((t, f, w), n)| format!("({t}, {f}, {w}) {n}x")).collect::<Vec<_>>().join("; "));
            }
        }
        eprintln!("[gpu-icd] {}", lock_report());
        eprintln!("[gpu-icd] blokada wg poleceń: {}", lock_top());
        if diffstat_enabled() {
            use std::sync::atomic::Ordering::Relaxed;
            let (sent, bytes, lines) = (DIFF_SENT.load(Relaxed), DIFF_BYTES.load(Relaxed), DIFF_LINES.load(Relaxed));
            eprintln!("[gpu-icd] różnice względem poprzednio wysłanego: wysłano {} MB, zmienione bajty {} MB ({:.0}%), zmienione linie 64 B {} MB ({:.0}%)", sent >> 20, bytes >> 20, 100.0 * bytes as f64 / sent.max(1) as f64, lines >> 20, 100.0 * lines as f64 / sent.max(1) as f64);
            let (win, dup, dupc, zero) = (DUP_WINDOWS_BYTES.load(Relaxed), DUP_SEEN_BYTES.load(Relaxed), DUP_SEEN_CHANGED_BYTES.load(Relaxed), DUP_ZERO_BYTES.load(Relaxed));
            eprintln!("[gpu-icd] cache po zawartości (okna 4 KiB): sprawdzono {} MB, już wysyłane gdziekolwiek {} MB ({:.0}%), z tego zmienione względem tego samego miejsca {} MB ({:.0}%), okna zerowe {} MB ({:.0}%)", win >> 20, dup >> 20, 100.0 * dup as f64 / win.max(1) as f64, dupc >> 20, 100.0 * dupc as f64 / win.max(1) as f64, zero >> 20, 100.0 * zero as f64 / win.max(1) as f64);
        }
        {
            use std::sync::atomic::Ordering::Relaxed;
            eprintln!("[gpu-icd] wpisywanie odświeżeń: różnice {} ms, doczytywanie {} ms w {} obiegach", REFRESH_APPLY_NS.load(Relaxed) / 1_000_000, REFRESH_DRAIN_NS.load(Relaxed) / 1_000_000, REFRESH_DRAINS.load(Relaxed));
        }
        if let Some(l) = crate::latency::report_and_reset() {
            eprintln!("[gpu-icd] {l}");
        }
        trace_flush();
    }
}

/// Plik śladu otwarty raz i buforowany (poprzednio: otwarcie, zapis i zamknięcie przy KAŻDYM poleceniu).
fn trace_sink() -> Option<&'static std::sync::Mutex<std::io::BufWriter<std::fs::File>>> {
    static SINK: std::sync::OnceLock<Option<std::sync::Mutex<std::io::BufWriter<std::fs::File>>>> = std::sync::OnceLock::new();
    SINK.get_or_init(|| {
        let path = std::env::var("GPU_ICD_TRACE").ok()?;
        let f = std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?;
        Some(std::sync::Mutex::new(std::io::BufWriter::with_capacity(1 << 20, f)))
    })
    .as_ref()
}

fn trace_text(line: &str) {
    if !flags().trace {
        return;
    }
    if let Some(sink) = trace_sink() {
        use std::io::Write;
        let _ = writeln!(sink.lock().unwrap_or_else(|e| e.into_inner()), "{line}");
    }
}

/// Zapisuje bufor śladu na dysk (wołane z cyklicznych liczników i przy zniszczeniu instancji).
pub fn trace_flush() {
    if let Some(sink) = trace_sink() {
        use std::io::Write;
        let _ = sink.lock().unwrap_or_else(|e| e.into_inner()).flush();
    }
}

/// `GPU_ICD_TRACE=<plik>`: dopisuje nazwę każdego polecenia aplikacji i zwróconą wartość (diagnostyka awarii gier).
fn trace(name: &str, ret: u64, micros: u128) {
    if !flags().trace {
        return;
    }
    if let Some(sink) = trace_sink() {
        use std::io::Write;
        let _ = writeln!(sink.lock().unwrap_or_else(|e| e.into_inner()), "{name} -> {:#x} [{micros}us]", ret as u32 as i32);
    }
}

/// Alokacje, które w normalnym działaniu mogą się nie powieść i których aplikacja oczekuje wyniku (pełna pula deskryptorów =>
/// nowa pula i ponowna próba; brak pamięci => inny typ/heap), więc nie mogą być optymistyczne.
fn may_fail_legitimately(name: &str) -> bool {
    matches!(name, "vkAllocateDescriptorSets" | "vkAllocateMemory")
}

/// `VK_PIPELINE_CREATE_FAIL_ON_PIPELINE_COMPILE_REQUIRED_BIT`: aplikacja pyta, czy potok jest w pamięci podręcznej, i oczekuje
/// prawdziwego wyniku (`VK_PIPELINE_COMPILE_REQUIRED`), więc takie tworzenie nie może być optymistyczne.
const PIPELINE_FAIL_ON_COMPILE_REQUIRED: u32 = 0x100;

/// Czy `vkCreate*Pipelines` zawiera choć jedną strukturę z flagą `FAIL_ON_PIPELINE_COMPILE_REQUIRED` (wymaga synchronicznej odpowiedzi).
///
/// # Safety
/// `slots[2]` i `slots[3]` muszą opisywać `createInfoCount` i `pCreateInfos` zgodnie z deklaracją polecenia.
unsafe fn is_pipeline_probe(name: &str, slots: &[u64]) -> bool {
    let info = match name {
        "vkCreateGraphicsPipelines" => "VkGraphicsPipelineCreateInfo",
        "vkCreateComputePipelines" => "VkComputePipelineCreateInfo",
        "vkCreateRayTracingPipelinesKHR" => return pipeline_infos_have_flag(slots, 3, 4, "VkRayTracingPipelineCreateInfoKHR"),
        _ => return false,
    };
    pipeline_infos_have_flag(slots, 2, 3, info)
}

unsafe fn pipeline_infos_have_flag(slots: &[u64], count_slot: usize, ptr_slot: usize, struct_name: &str) -> bool {
    let (Some(&count), Some(&ptr)) = (slots.get(count_slot), slots.get(ptr_slot)) else { return false };
    let Some(size) = gpu_proto::meta::find_struct(struct_name).map(|m| m.size as usize) else { return false };
    if ptr == 0 || count > 4096 {
        return false;
    }
    (0..count as usize).any(|i| {
        let base = (ptr as *const u8).add(i * size);
        if std::ptr::read_unaligned(base.add(16) as *const u32) & PIPELINE_FAIL_ON_COMPILE_REQUIRED != 0 {
            return true;
        }
        // VK_KHR_maintenance5: flagi mogą siedzieć w `VkPipelineCreateFlags2CreateInfo` (sType 1000470005, flags u64 @16) w łańcuchu pNext (vkd3d-proton tak robi,
        // gdy sterownik ogłasza maintenance5); wtedy pole `flags` jest zerem i samo `flags` nie wystarcza.
        let mut next = std::ptr::read_unaligned(base.add(8) as *const *const u8);
        for _ in 0..32 {
            if next.is_null() {
                break;
            }
            if std::ptr::read_unaligned(next as *const u32) == 1_000_470_005 && std::ptr::read_unaligned(next.add(16) as *const u64) & PIPELINE_FAIL_ON_COMPILE_REQUIRED as u64 != 0 {
                return true;
            }
            next = std::ptr::read_unaligned(next.add(8) as *const *const u8);
        }
        false
    })
}

/// Pamięci do tego rozmiaru zawsze odświeżamy po oczekiwaniu (tanie, a aplikacja może czytać wynik z dowolnego typu).
const REFRESH_ALWAYS_BELOW: u64 = 16 * 1024 * 1024;

/// Czy typ pamięci ma HOST_CACHED (0x8): z takiej pamięci aplikacje czytają wyniki GPU i ona jest szybka do odczytu.
/// Duże pamięci bez tej flagi to sterty wysyłkowe (write-combined), z których CPU praktycznie nie czyta (natywnie też jest to wolne).
/// Czy typ pamięci przydzielanej przez `vkAllocateMemory` ma HOST_CACHED; `None`, gdy typu nie da się ustalić.
unsafe fn memory_is_cached(st: &mut InstState, slots: &[u64], cmd: &gpu_proto::meta::CommandMeta, args: *const u8) -> Option<bool> {
    let idx = gpu_vkcodec::codec::arg_uint(cmd, args, "pAllocateInfo->memoryTypeIndex")?;
    let dev = IcdCtx.handle_to_wire("VkDevice", slots[0]).unwrap_or(0);
    let pdev = st.device_pdev.get(&dev).copied()?;
    let props = st.query_props(pdev)?;
    let at = 20 + idx as usize * 8;
    props.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).map(|f| {
        LAST_MEMORY_FLAGS.store(f, std::sync::atomic::Ordering::Relaxed);
        f & 0x8 != 0
    })
}

/// Flagi właściwości typu pamięci ostatnio alokowanej (do księgowania w `mem_flags`; zapis i odczyt pod blokadą instancji).
static LAST_MEMORY_FLAGS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

const STYPE_MEMORY_DEDICATED_REQUIREMENTS: u32 = 1_000_127_000;

/// Rozpoznaje zapytania o wymagania pamięci: (obiekt, wskaźnik na `VkMemoryRequirements`, wskaźnik na ewentualne
/// `VkMemoryDedicatedRequirements` w odpowiedzi). `None`, gdy zapytanie ma inne rozszerzenia (nie cache'ujemy).
unsafe fn memreq_target(name: &str, slots: &[u64]) -> Option<(u64, *mut u8, Option<*mut u8>)> {
    let two = name.ends_with('2');
    match name {
        "vkGetImageMemoryRequirements" | "vkGetImageMemoryRequirements2" | "vkGetBufferMemoryRequirements" | "vkGetBufferMemoryRequirements2" => {}
        _ => return None,
    }
    if slots.len() < 3 || slots[2] == 0 {
        return None;
    }
    if !two {
        return Some((slots[1], slots[2] as *mut u8, None));
    }
    // pInfo: sType @0, pNext @8 (musi być puste), obiekt @16; wynik: VkMemoryRequirements2 (dane @16, pNext @8).
    let (info, out) = (slots[1] as *const u8, slots[2] as *mut u8);
    if info.is_null() || std::ptr::read_unaligned(info.add(8) as *const u64) != 0 {
        return None;
    }
    let next = std::ptr::read_unaligned(out.add(8) as *const u64) as *mut u8;
    let dedicated = if next.is_null() {
        None
    } else {
        // Jedyny dozwolony element łańcucha odpowiedzi: VkMemoryDedicatedRequirements bez dalszego pNext.
        if std::ptr::read_unaligned(next as *const u32) != STYPE_MEMORY_DEDICATED_REQUIREMENTS || std::ptr::read_unaligned(next.add(8) as *const u64) != 0 {
            return None;
        }
        Some(next)
    };
    Some((std::ptr::read_unaligned(info.add(16) as *const u64), out.add(16), dedicated))
}

/// Odpowiedź z cache; `Some(0)` oznacza, że wynik został wpisany i polecenie jest załatwione.
unsafe fn memreq_cached(st: &mut InstState, name: &str, slots: &[u64]) -> Option<u64> {
    let (obj, out, dedicated) = memreq_target(name, slots)?;
    let dev = IcdCtx.handle_to_wire("VkDevice", slots[0]).unwrap_or(0);
    let (size, align, bits, ded) = st.memreq.lookup(dev, obj, dedicated.is_some())?;
    std::ptr::write_unaligned(out as *mut u64, size);
    std::ptr::write_unaligned(out.add(8) as *mut u64, align);
    std::ptr::write_unaligned(out.add(16) as *mut u32, bits);
    if let (Some(node), Some((prefers, requires))) = (dedicated, ded) {
        std::ptr::write_unaligned(node.add(16) as *mut u32, prefers);
        std::ptr::write_unaligned(node.add(20) as *mut u32, requires);
    }
    Some(0)
}

/// `vkGetDeviceImageMemoryRequirements[KHR](device, pInfo, pMemoryRequirements)`: (klucz parametrów, wynik `VkMemoryRequirements`, opcjonalne
/// `VkMemoryDedicatedRequirements`). `None`, gdy zapytanie nie jest tym poleceniem albo ma nieznane rozszerzenia.
unsafe fn devreq_target(name: &str, slots: &[u64]) -> Option<(Vec<u8>, *mut u8, Option<*mut u8>)> {
    if !matches!(name, "vkGetDeviceImageMemoryRequirements" | "vkGetDeviceImageMemoryRequirementsKHR") || slots.len() < 3 || slots[1] == 0 || slots[2] == 0 {
        return None;
    }
    let key = crate::memreq::MemReqCache::device_image_key(slots[1] as *const u8)?;
    let out = slots[2] as *mut u8;
    let next = std::ptr::read_unaligned(out.add(8) as *const u64) as *mut u8;
    let dedicated = if next.is_null() {
        None
    } else {
        if std::ptr::read_unaligned(next as *const u32) != STYPE_MEMORY_DEDICATED_REQUIREMENTS || std::ptr::read_unaligned(next.add(8) as *const u64) != 0 {
            return None;
        }
        Some(next)
    };
    Some((key, out.add(16), dedicated))
}

unsafe fn devreq_cached(st: &mut InstState, name: &str, slots: &[u64]) -> Option<u64> {
    let (key, out, dedicated) = devreq_target(name, slots)?;
    let dev = IcdCtx.handle_to_wire("VkDevice", slots[0]).unwrap_or(0);
    let (size, align, bits, ded) = st.memreq.lookup_key(dev, &key, dedicated.is_some())?;
    std::ptr::write_unaligned(out as *mut u64, size);
    std::ptr::write_unaligned(out.add(8) as *mut u64, align);
    std::ptr::write_unaligned(out.add(16) as *mut u32, bits);
    if let (Some(node), Some((prefers, requires))) = (dedicated, ded) {
        std::ptr::write_unaligned(node.add(16) as *mut u32, prefers);
        std::ptr::write_unaligned(node.add(20) as *mut u32, requires);
    }
    Some(0)
}

unsafe fn devreq_store(st: &mut InstState, name: &str, slots: &[u64]) {
    let Some((key, out, dedicated)) = devreq_target(name, slots) else { return };
    let dev = IcdCtx.handle_to_wire("VkDevice", slots[0]).unwrap_or(0);
    let size = std::ptr::read_unaligned(out as *const u64);
    let align = std::ptr::read_unaligned(out.add(8) as *const u64);
    let bits = std::ptr::read_unaligned(out.add(16) as *const u32);
    let ded = dedicated.map(|n| (std::ptr::read_unaligned(n.add(16) as *const u32), std::ptr::read_unaligned(n.add(20) as *const u32)));
    st.memreq.store_key(dev, key, (size, align, bits, ded));
}

/// Po prawdziwej odpowiedzi serwera zapamiętuje wynik dla klucza tego obiektu.
unsafe fn memreq_store(st: &mut InstState, name: &str, slots: &[u64]) {
    let Some((obj, out, dedicated)) = memreq_target(name, slots) else { return };
    let dev = IcdCtx.handle_to_wire("VkDevice", slots[0]).unwrap_or(0);
    let size = std::ptr::read_unaligned(out as *const u64);
    let align = std::ptr::read_unaligned(out.add(8) as *const u64);
    let bits = std::ptr::read_unaligned(out.add(16) as *const u32);
    let ded = dedicated.map(|n| (std::ptr::read_unaligned(n.add(16) as *const u32), std::ptr::read_unaligned(n.add(20) as *const u32)));
    st.memreq.store(dev, obj, (size, align, bits, ded));
}

/// Rozwija `vkUpdateDescriptorSetWithTemplate(device, set, template, pData)` do `vkUpdateDescriptorSets` z jawnymi zapisami.
unsafe fn update_with_template(st: &mut InstState, slots: &[u64]) -> u64 {
    let (device, set, template, data) = (slots[0], slots[1], slots[2], slots[3] as *const u8);
    let Some(entries) = st.templates.get(&template).cloned() else { return 0 };
    let Some(w) = crate::templates::build_writes(&entries, data, set) else {
        eprintln!("gpu-icd: szablon deskryptorów z nieobsługiwanym typem (inline uniform block?)");
        return 0;
    };
    let Some((op, _)) = gpu_proto::meta::find_command("vkUpdateDescriptorSets") else { return 0 };
    if w.count == 0 {
        return 0;
    }
    let mut args = [device, w.count as u64, w.bytes.as_ptr() as u64, 0, 0];
    exec(st, op, &mut args)
}

/// Wykonuje polecenie o kodzie `op` z gotowymi slotami parametrów (tak samo dla aplikacji i dla ICD, które wydaje własne polecenia).
///
/// # Safety
/// Sloty muszą zawierać poprawne wartości parametrów polecenia (wskaźniki do żywej pamięci).
pub(crate) unsafe fn exec(st: &mut InstState, op: u16, slots: &mut [u64]) -> u64 {
    exec_with(st, op, slots, false)
}

/// G3: ostatnia znana wartość semafora czasowego (dolne ograniczenie, monotoniczne): licznik obserwowany przez aplikację nigdy nie maleje.
struct SemState {
    value: u64,
    /// Ile kolejnych odczytów z cache nie zobaczyło zmiany (po 3 następny idzie blokująco do serwera: gwarancja postępu pętli odpytującej).
    stale: u32,
    inflight: bool,
}
static SEM: std::sync::Mutex<Option<HashMap<u64, SemState>>> = std::sync::Mutex::new(None);
/// Przyczyny skanu pamięci hosta (settle_memory): [wypchnięcie partii, odczyt leniwy, wypchnięcie przy EndCommandBuffer, spekulacja G1, obieg synchroniczny].
pub static SETTLE_NS: [std::sync::atomic::AtomicU64; 5] = [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];
pub static SETTLE_BY: [std::sync::atomic::AtomicU64; 5] = [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];
pub static SEM_LOCAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static SEM_REFRESH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static SEM_SYNC: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn sem_op() -> u16 {
    static OP: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    *OP.get_or_init(|| gpu_proto::meta::find_command("vkGetSemaphoreCounterValue").map_or(u16::MAX, |(op, _)| op))
}

/// Zapisuje wartość (max z dotychczasową); `fresh` = z odpowiedzi serwera (zeruje licznik odczytów bez zmiany i znacznik odświeżenia w locie).
/// Opóźnienie ukończenia pracy zgłoszonej `vkQueueSubmit2` z sygnałem semafora czasowego: od zgłoszenia do chwili, gdy klient dowiaduje się o osiągnięciu wartości
/// (diagnostyka luki do natywnego FPS; obejmuje wykonanie na serwerze i drogę powrotną). Przedziały [<2,<5,<10,<20,<40,<80,>=80 ms].
static SUBMITS: std::sync::Mutex<Option<std::collections::HashMap<u64, std::collections::VecDeque<(u64, std::time::Instant)>>>> = std::sync::Mutex::new(None);
static SUBMIT_LAT: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];
static SUBMIT_LAT_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// # Safety
/// `slots` to parametry `vkQueueSubmit2[KHR]` (queue, submitCount, pSubmits, fence) z wywołania aplikacji.
unsafe fn submit_note(name: &str, slots: &[u64]) {
    if !flags().periodic || !name.starts_with("vkQueueSubmit2") || slots.len() < 3 || slots[2] == 0 {
        return;
    }
    let now = std::time::Instant::now();
    let mut g = SUBMITS.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(Default::default);
    for i in 0..(slots[1] as usize).min(64) {
        let sub = (slots[2] as *const u8).add(i * 64); // VkSubmitInfo2 (64 B): signalSemaphoreInfoCount @48, pSignalSemaphoreInfos @56
        let (n, ps) = (std::ptr::read_unaligned(sub.add(48) as *const u32).min(16) as usize, std::ptr::read_unaligned(sub.add(56) as *const u64) as *const u8);
        if ps.is_null() {
            continue;
        }
        for j in 0..n {
            let info = ps.add(j * 48); // VkSemaphoreSubmitInfo (48 B): semaphore @16, value @24
            let (sem, val) = (std::ptr::read_unaligned(info.add(16) as *const u64), std::ptr::read_unaligned(info.add(24) as *const u64));
            let q = m.entry(sem).or_default();
            if q.len() >= 256 {
                q.pop_front();
            }
            q.push_back((val, now));
        }
    }
}

fn submit_observed(sem: u64, value: u64) {
    let mut g = SUBMITS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(q) = g.as_mut().and_then(|m| m.get_mut(&sem)) else { return };
    let now = std::time::Instant::now();
    while q.front().is_some_and(|(v, _)| *v <= value) {
        let (_, t) = q.pop_front().unwrap();
        let us = now.duration_since(t).as_micros() as u64;
        let b = [2000u64, 5000, 10_000, 20_000, 40_000, 80_000].iter().position(|l| us < *l).unwrap_or(6);
        SUBMIT_LAT[b].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        SUBMIT_LAT[7].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        SUBMIT_LAT_US.fetch_add(us, std::sync::atomic::Ordering::Relaxed);
    }
}

pub fn submit_latency_report() -> String {
    let n = SUBMIT_LAT[7].load(std::sync::atomic::Ordering::Relaxed);
    if n == 0 {
        return String::new();
    }
    let b: Vec<u64> = (0..7).map(|i| SUBMIT_LAT[i].load(std::sync::atomic::Ordering::Relaxed)).collect();
    format!("{n} zgłoszeń, średnio {} µs; przedziały [<2, <5, <10, <20, <40, <80, >=80 ms]: {b:?}", SUBMIT_LAT_US.load(std::sync::atomic::Ordering::Relaxed) / n)
}

fn sem_store(sem: u64, value: u64, fresh: bool) {
    submit_observed(sem, value);
    let mut g = SEM.lock().unwrap_or_else(|e| e.into_inner());
    let m = g.get_or_insert_with(Default::default);
    let e = m.entry(sem).or_insert(SemState { value, stale: 0, inflight: false });
    if value > e.value {
        e.value = value;
        e.stale = 0;
    }
    if fresh {
        e.inflight = false;
    }
}

fn sem_refresh_failed(sem: u64) {
    if let Some(e) = SEM.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|m| m.get_mut(&sem)) {
        e.inflight = false;
        e.stale = 3;
    }
}

/// Podnosi znane wartości semaforów po zakończonym `vkWaitSemaphores` (tryb "wszystkie"): aplikacja zaraz zobaczy co najmniej tyle.
///
/// # Safety
/// `info` to `VkSemaphoreWaitInfo` z wywołania aplikacji.
unsafe fn sem_raise_from_wait(info: u64) {
    if info == 0 {
        return;
    }
    let p = info as *const u8;
    let n = std::ptr::read_unaligned(p.add(20) as *const u32).min(64) as usize;
    if std::ptr::read_unaligned(p.add(16) as *const u32) & 1 != 0 && n != 1 {
        return; // VK_SEMAPHORE_WAIT_ANY_BIT przy wielu semaforach: nie wiadomo, który (jeden semafor: ANY = ALL)
    }
    let (sems, vals) = (std::ptr::read_unaligned(p.add(24) as *const u64) as *const u64, std::ptr::read_unaligned(p.add(32) as *const u64) as *const u64);
    if sems.is_null() || vals.is_null() {
        return;
    }
    for i in 0..n {
        sem_store(std::ptr::read_unaligned(sems.add(i)), std::ptr::read_unaligned(vals.add(i)), false);
    }
}

/// Odpowiedź z cache albo `None` (idź do serwera). Zwraca wartość i czy zlecić odświeżenie.
fn sem_cache_try(sem: u64) -> Option<(u64, bool)> {
    let mut g = SEM.lock().unwrap_or_else(|e| e.into_inner());
    let e = g.as_mut()?.get_mut(&sem)?;
    if e.stale >= 3 {
        e.stale = 0;
        return None;
    }
    e.stale += 1;
    let refresh = !e.inflight;
    e.inflight = true;
    Some((e.value, refresh))
}

/// Odświeżenie licznika w tle: samo zapytanie + Sync, BEZ zaległej partii poleceń (nie wolno jej wysłać bez wcześniejszego skanu pamięci), więc wartość
/// jest co najwyżej nieaktualna (dolne ograniczenie), nigdy za wysoka.
///
/// # Safety
/// `dev` i `sem` to uchwyty z wywołania aplikacji.
unsafe fn sem_refresh(st: &mut InstState, op: u16, dev: u64, sem: u64) {
    let mut tmp = 0u64;
    let slots: [u64; 3] = [dev, sem, &mut tmp as *mut u64 as u64];
    let mut e = Encoder::new();
    if encode_command(op, slots.as_ptr() as *const u8, &mut e, &IcdCtx).is_err() {
        sem_refresh_failed(sem);
        return;
    }
    let reqs = [Request::Query { data: e.finish() }, Request::Sync];
    let Ok(ticket) = st.client.send_many(&reqs) else {
        sem_refresh_failed(sem);
        return;
    };
    PREFETCH.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(ticket, Deferred::Sem(sem));
    st.client.shared().defer(ticket);
    SEM_REFRESH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// G1: ile spekulacyjnych zapytań o deskryptory wysłano, ile odpowiedzi wpisano do cache, ile pominięto (limit w locie).
pub static PREFETCH_SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static PREFETCH_DONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Diagnostyka G1: czemu zapytanie o obraz poszło na serwer mimo spekulacji (0: widok nieznany, 1: znany, inny kształt, 2: znany, ten sam kształt (wyścig albo klucz),
/// 3: sampler niezerowy, 4: zbyt wiele kształtów).
pub static PREFETCH_MISS_WHY: [std::sync::atomic::AtomicU64; 5] = [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];
static PREFETCHED_VIEWS: std::sync::Mutex<Option<std::collections::HashMap<u64, Vec<(u32, u32)>>>> = std::sync::Mutex::new(None);
pub static PREFETCH_SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const PREFETCH_MAX_INFLIGHT: usize = 256;
/// Bilet zapytania -> (klucz cache, rozmiar deskryptora): odpowiedź odbiera dowolny czekający wątek (`link::finish_deferred`).
static PREFETCH: std::sync::Mutex<Option<HashMap<u64, Deferred>>> = std::sync::Mutex::new(None);

enum Deferred {
    /// Spekulacyjny deskryptor: (klucz cache, rozmiar).
    Desc(Vec<u8>, usize),
    /// Odświeżenie licznika semafora czasowego (G3).
    Sem(u64),
}

/// G1: po utworzeniu widoku obrazu dosyła do serwera `vkGetDescriptorEXT` dla każdego znanego kształtu zapytania (typ, układ) bez czekania na
/// odpowiedź. Serwer wykona je w kolejności strumienia (po utworzeniu widoku), a odpowiedź ląduje w cache deskryptorów, zanim gra o nią zapyta:
/// zapytanie gry staje się trafieniem w cache zamiast obiegu po sieci (16 ms w scenie 3 Tomb Raidera).
///
/// # Safety
/// `dev` to uchwyt urządzenia z wywołania aplikacji; `view` to identyfikator właśnie nadany widokowi.
unsafe fn prefetch_view_descriptors(st: &mut InstState, dev: u64, view: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let op = descriptor_op();
    if COMMANDS.get(op as usize).is_none() {
        return;
    }
    for (ty, size, sampler, layout) in st.desc_shapes.clone() {
        if size == 0 || size > DESC_CACHE_MAX_BYTES {
            continue;
        }
        if PREFETCH.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.len() >= PREFETCH_MAX_INFLIGHT) {
            PREFETCH_SKIPPED.fetch_add(1, Relaxed);
            return;
        }
        // VkDescriptorImageInfo {sampler, imageView, imageLayout}; VkDescriptorGetInfoEXT {sType, pNext, type, data.pSampledImage/pStorageImage}.
        let mut img = [0u8; 24];
        img[0..8].copy_from_slice(&sampler.to_le_bytes());
        img[8..16].copy_from_slice(&view.to_le_bytes());
        img[16..20].copy_from_slice(&layout.to_le_bytes());
        let mut info = [0u8; 32];
        info[0..4].copy_from_slice(&1_000_316_005u32.to_le_bytes());
        info[16..20].copy_from_slice(&ty.to_le_bytes());
        info[24..32].copy_from_slice(&(img.as_ptr() as u64).to_le_bytes());
        let mut out = vec![0u8; size as usize];
        let slots: [u64; 4] = [dev, info.as_ptr() as u64, size, out.as_mut_ptr() as u64];
        let mut e = Encoder::new();
        if encode_command(op, slots.as_ptr() as *const u8, &mut e, &IcdCtx).is_err() {
            return;
        }
        let key = e.finish();
        if DESC_CACHE.read().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains_key(&key)) {
            continue;
        }
        if st.scan_pending {
            st.settle_memory();
            SETTLE_BY[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let mut reqs: Vec<Request> = Vec::with_capacity(3);
        if !st.batch.is_empty() {
            let data = std::mem::take(&mut st.batch);
            st.stats.cmd_bytes += data.len() as u64;
            st.stats.cmd_batches += 1;
            reqs.push(Request::Cmds { data });
        }
        reqs.push(Request::Query { data: key.clone() });
        reqs.push(Request::Sync);
        let Ok(base) = st.client.send_many(&reqs) else { return };
        let ticket = base;
        PREFETCH.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(ticket, Deferred::Desc(key, size as usize));
        st.client.shared().defer(ticket);
        PREFETCH_SENT.fetch_add(1, Relaxed);
        let mut g = PREFETCHED_VIEWS.lock().unwrap_or_else(|e| e.into_inner());
        let m = g.get_or_insert_with(Default::default);
        if m.len() > 400_000 {
            m.clear();
        }
        m.entry(view).or_default().push((ty, layout));
    }
}

/// Odpowiedź na spekulacyjne zapytanie (bilet `ticket`): wpisuje deskryptor do cache. Wołane z `link::finish_deferred` przez wątek, który odbiera odroczone odpowiedzi.
pub(crate) fn prefetch_reply(ticket: u64, r: &Result<Response, gpu_renderd::client::ClientError>) {
    let Some(item) = PREFETCH.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|m| m.remove(&ticket)) else { return };
    let Ok(Response::Data(d)) = r else {
        if let Deferred::Sem(sem) = item {
            sem_refresh_failed(sem);
        }
        return;
    };
    let result = d.get(..4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(-1);
    let (op, size) = match &item {
        Deferred::Desc(_, size) => (descriptor_op(), *size),
        Deferred::Sem(_) => (sem_op(), 8),
    };
    if result < 0 {
        if let Deferred::Sem(sem) = item {
            sem_refresh_failed(sem);
        }
        return;
    }
    let Some(cmd) = COMMANDS.get(op as usize) else { return };
    let mut out = vec![0u8; size.max(8)];
    let slots: [u64; 4] = [0, 0, if matches!(item, Deferred::Desc(..)) { size as u64 } else { out.as_mut_ptr() as u64 }, out.as_mut_ptr() as u64];
    let mut dec = Decoder::new(d.get(4..).unwrap_or(&[]));
    // SAFETY: `slots` opisuje bufor `out` o rozmiarze co najmniej `size`, jak w zwykłej odpowiedzi na to polecenie.
    let ok = unsafe { decode_out_params(cmd, slots.as_ptr() as *const u8, &mut dec) }.is_ok();
    match item {
        Deferred::Desc(key, _) if ok => {
            desc_cache_store(key, out);
            PREFETCH_DONE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Deferred::Sem(sem) => {
            if ok {
                sem_store(sem, u64::from_le_bytes(out[..8].try_into().unwrap_or([0; 8])), true);
            } else {
                sem_refresh_failed(sem);
            }
        }
        _ => {}
    }
}

/// Jak `exec`; `force_async` wymusza drogę partii (bez odpowiedzi) także dla poleceń z oczekiwaniem (np. `vkWaitForFences`),
/// gdy wynik nie jest potrzebny, a serwer ma je tylko wykonać w kolejności.
///
/// # Safety
/// Jak `exec`.
/// Obiegi po sieci przy zapytaniach/oczekiwaniach wg nazwy polecenia (tylko przy `GPU_ICD_STATS`).
static RT_BY_NAME: std::sync::Mutex<Vec<(&'static str, u64)>> = std::sync::Mutex::new(Vec::new());
static SCAN_Q: [std::sync::atomic::AtomicU64; 2] = [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];
static SCAN_Q_NS: [std::sync::atomic::AtomicU64; 2] = [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

pub(crate) unsafe fn exec_begin(st: &mut InstState, op: u16, slots: &mut [u64], force_async: bool) -> Step {
    let Some(cmd) = COMMANDS.get(op as usize) else { return Step::Done(VK_ERROR_INITIALIZATION_FAILED as u32 as u64) };
    let params = cmd.params();
    let fail = |e: i32| -> u64 { e as u32 as u64 };
    let args = slots.as_ptr() as *const u8;

    // Księgowość deskryptorów: układy i pule zapamiętujemy, a alokację zestawów odpowiadamy od razu tylko wtedy, gdy pula na pewno starczy.
    let mut speculated = false;
    let mut audited = false;
    let mut alloc_ctx: Option<(u64, Vec<u64>)> = None;
    match cmd.name {
        "vkResetDescriptorPool" => st.desc.pool_reset(slots[1]),
        "vkDestroyDescriptorPool" => st.desc.pool_destroyed(slots[1]),
        "vkDestroyDescriptorSetLayout" => st.desc.layout_destroyed(slots[1]),
        "vkAllocateDescriptorSets" if slots[1] != 0 => {
            let info = slots[1] as *const u8;
            let pnext = std::ptr::read_unaligned(info.add(8) as *const u64) != 0;
            let pool = std::ptr::read_unaligned(info.add(16) as *const u64);
            let n = std::ptr::read_unaligned(info.add(24) as *const u32).min(4096) as usize;
            let lp = std::ptr::read_unaligned(info.add(32) as *const u64) as *const u64;
            let layouts: Vec<u64> = if lp.is_null() { Vec::new() } else { (0..n).map(|i| std::ptr::read_unaligned(lp.add(i))).collect() };
            let predicted = flags().desc_spec && !DESC_SPEC_BROKEN.load(std::sync::atomic::Ordering::Relaxed) && st.desc.would_fit(pool, &layouts, pnext);
            audited = predicted && {
                let n = DESC_SPEC_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                n.is_multiple_of(DESC_SPEC_AUDIT_EVERY) || (n < 256 && n.is_multiple_of(8))
            };
            speculated = predicted && !audited && st.desc.try_allocate(pool, &layouts, pnext);
            alloc_ctx = Some((pool, layouts));
        }
        _ => {}
    }
    // G3: licznik semafora czasowego z lokalnej pamięci (monotonicznej), odświeżany w tle; co 4. odczyt bez zmiany idzie blokująco do serwera.
    if flags().sem_cache && matches!(cmd.name, "vkGetSemaphoreCounterValue" | "vkGetSemaphoreCounterValueKHR") && slots.len() >= 3 && slots[2] != 0 && !st.device_lost {
        if let Some((value, refresh)) = sem_cache_try(slots[1]) {
            std::ptr::write_unaligned(slots[2] as *mut u64, value);
            SEM_LOCAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if refresh {
                sem_refresh(st, op, slots[0], slots[1]);
            }
            return Step::Done(0);
        }
        SEM_SYNC.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    // vkSignalSemaphore z hosta podnosi znaną wartość od razu (VkSemaphoreSignalInfo: semaphore @16, value @24).
    if flags().sem_cache && matches!(cmd.name, "vkSignalSemaphore" | "vkSignalSemaphoreKHR") && slots.len() >= 2 && slots[1] != 0 {
        let p = slots[1] as *const u8;
        sem_store(std::ptr::read_unaligned(p.add(16) as *const u64), std::ptr::read_unaligned(p.add(24) as *const u64), false);
    }
    // Wymagania pamięci: identyczne obrazy i bufory dostają odpowiedź z cache, bez obiegu po sieci.
    submit_note(cmd.name, slots);
    if let Some(done) = memreq_cached(st, cmd.name, slots) {
        return Step::Done(done);
    }
    if let Some(done) = devreq_cached(st, cmd.name, slots) {
        return Step::Done(done);
    }
    // Deskryptory buforów (UNIFORM/STORAGE) liczone lokalnie, gdy wzór został sprawdzony na odpowiedziach serwera (patrz `descsynth`).
    if cmd.name == "vkGetDescriptorEXT" && slots.len() >= 4 && slots[3] != 0 {
        if let Some((ty, address, range)) = crate::descsynth::input_of(slots[1] as *const u8) {
            if let Some(d) = st.synth.try_local(ty, slots[2] as usize, address, range) {
                std::ptr::copy_nonoverlapping(d.as_ptr(), slots[3] as *mut u8, d.len());
                st.stats.desc_synth += 1;
                return Step::Done(0);
            }
        }
        if let Some((address, range, format)) = crate::descsynth::texel_input_of(slots[1] as *const u8) {
            if let Some(d) = st.texel.try_local(slots[2] as usize, address, range, format) {
                std::ptr::copy_nonoverlapping(d.as_ptr(), slots[3] as *mut u8, d.len());
                st.stats.desc_synth += 1;
                return Step::Done(0);
            }
        }
    }
    // DIAGNOSTYKA górnej granicy zysku (`GPU_ICD_DIAG_FAKE_DESC=1`): deskryptor bez odpowiedzi serwera (zera) — obraz będzie błędny, liczy się tylko FPS.
    if cmd.name == "vkGetDescriptorEXT" && slots.len() >= 4 && slots[3] != 0 && slots[2] <= DESC_CACHE_MAX_BYTES {
        static FAKE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *FAKE.get_or_init(|| std::env::var("GPU_ICD_DIAG_FAKE_DESC").is_ok_and(|v| v == "1")) {
            std::ptr::write_bytes(slots[3] as *mut u8, 0, slots[2] as usize);
            return Step::Done(0);
        }
        // `=2`: górna granica schematu tokenów — deskryptor OBRAZU (typ 0..3) bez pytania serwera dostaje ostatnią PRAWDZIWĄ odpowiedź tego rozmiaru (poprawny indeks dla GPU,
        // ale zły obraz), więc nie ma obiegu sieciowego, a GPU nie dostaje zer.
        static FAKE2: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *FAKE2.get_or_init(|| std::env::var("GPU_ICD_DIAG_FAKE_DESC").is_ok_and(|v| v == "2")) && slots[1] != 0 {
            let ty = std::ptr::read_unaligned((slots[1] as *const u8).add(16) as *const u32);
            if ty <= 3 {
                if let Some(v) = LAST_IMG_DESC.lock().unwrap_or_else(|e| e.into_inner()).get(&(slots[2] as usize)) {
                    std::ptr::copy_nonoverlapping(v.as_ptr(), slots[3] as *mut u8, v.len());
                    return Step::Done(0);
                }
            }
        }
    }
    // Aktualizacja deskryptorów szablonem: dane zawierają uchwyty, więc rozwijamy ją do zwykłego vkUpdateDescriptorSets.
    if cmd.name == "vkUpdateDescriptorSetWithTemplate" {
        return Step::Done(update_with_template(st, slots));
    }
    // Kolejka wydana już wcześniej (to samo urządzenie, rodzina, indeks) wraca bez wysyłania.
    if cmd.name == "vkGetDeviceQueue" {
        let dev = IcdCtx.handle_to_wire("VkDevice", slots[0]).unwrap_or(0);
        if let Some(q) = st.queues.get(&(dev, slots[1] as u32, slots[2] as u32)) {
            std::ptr::write_unaligned(slots[3] as *mut usize, *q);
            return Step::Done(0);
        }
    }
    // Uchwyty wyjściowe nadaje klient: wpisujemy identyfikatory w pamięć aplikacji przed zakodowaniem.
    let mut disp_outs: Vec<(*mut u64, u64)> = Vec::new();
    let outs = match out_handles(cmd, args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("gpu-icd: {}: nie da się ustalić uchwytów wyjściowych: {e:?}", cmd.name);
            return Step::Done(fail(VK_ERROR_INITIALIZATION_FAILED));
        }
    };
    for (kind, ptr, n) in outs {
        for i in 0..n {
            let id = st.alloc_id();
            // Diagnostyka (`GPU_ICD_TRACE_VIEWS=1`): kto utworzył jaki uchwyt widoku bufora (Shadow of the Tomb Raider: serwer zgłosił nieznany `VkBufferView` w `vkCmdPushDescriptorSet`).
            if kind == "VkBufferView" && std::env::var_os("GPU_ICD_TRACE_VIEWS").is_some() {
                eprintln!("[gpu-icd] widok bufora {id:#x} utworzony (instancja {:p}, wątek {:?}, {})", &*st as *const _, std::thread::current().id(), cmd.name);
            }
            std::ptr::write_unaligned(ptr.add(i), id);
            if DISPATCHABLE.contains(&kind) {
                disp_outs.push((ptr.add(i), id));
            }
        }
    }
    if cmd.name.starts_with("vkQueueSubmit") {
        // vkd3d-proton zgłasza ok. 8 razy na klatkę, a skan 25 pamięci kosztuje ok. 70 µs każda. Aplikacja nie może legalnie zmienić pamięci
        // czytanej przez zgłoszoną pracę przed oczekiwaniem (a to jest punkt synchronizacji), więc skan odkładamy do wysłania partii.
        if flags().eager_scan {
            st.write_mapped();
        } else {
            st.scan_pending = true;
            crate::prescan::SCAN_PENDING.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        st.gpu_dirty = true;
        let (mut dsts, mut unknown) = (Vec::new(), flags().no_xfer_track);
        if flags().no_xfer_track || submit_may_write(cmd.name, slots, &mut dsts, &mut unknown) {
            st.xfer_dirty = true;
            if lazy_xfer_gate() {
                st.xfer_unknown |= unknown;
                for d in dsts {
                    if !st.xfer_written.contains(&d) {
                        st.xfer_written.push(d);
                    }
                }
            }
        }
        st.submit_gen += 1;
        crate::prescan::SUBMIT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let mut e = Encoder::new();
    if let Err(err) = encode_command(op, args, &mut e, &IcdCtx) {
        // Dotąd cichy błąd: polecenie znikało bez śladu (tak "zniknęły" deskryptory z `vkGetDescriptorEXT`). Raz na nazwę polecenia.
        static REPORTED: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
        let mut seen = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.contains(&cmd.name) {
            seen.push(cmd.name);
            eprintln!("gpu-icd: nie umiem zakodować {}: {err:?}", cmd.name);
        }
        return Step::Done(fail(VK_ERROR_INITIALIZATION_FAILED));
    }
    let bytes = e.finish();
    // `vkGetDescriptorEXT` (VK_EXT_descriptor_buffer): bajty deskryptora to funkcja zakodowanego żądania, więc powtórzenia idą z cache.
    let desc_key = (cmd.name == "vkGetDescriptorEXT" && slots.len() >= 4 && slots[3] != 0 && slots[2] <= DESC_CACHE_MAX_BYTES).then(|| bytes.clone());
    if let Some(key) = &desc_key {
        if desc_cache_hit(key, slots[3], slots[2]) {
            st.stats.desc_hits += 1;
            return Step::Done(0);
        }
        st.stats.desc_misses += 1;
        // VkDescriptorGetInfoEXT: `type` pod offsetem 16.
        let ty = if slots[1] != 0 { std::ptr::read_unaligned((slots[1] as *const u8).add(16) as *const u32) } else { u32::MAX };
        st.stats.desc_miss_by_type[(ty as usize).min(11)] += 1;
        // G1: kształt zapytania o deskryptor obrazu (typ, rozmiar, sampler, układ), z którego później budujemy zapytania spekulacyjne.
        if (ty == 2 || ty == 3) && slots[1] != 0 {
            let p = std::ptr::read_unaligned((slots[1] as *const u8).add(24) as *const u64) as *const u8;
            if !p.is_null() {
                let (sampler, layout) = (std::ptr::read_unaligned(p as *const u64), std::ptr::read_unaligned(p.add(16) as *const u32));
                let shape = (ty, slots[2], sampler, layout);
                if sampler == 0 && st.desc_shapes.len() < 8 && !st.desc_shapes.contains(&shape) {
                    st.desc_shapes.push(shape);
                    eprintln!("[gpu-icd] G1: nowy kształt zapytania o deskryptor obrazu: typ {ty}, rozmiar {}, układ {layout}", slots[2]);
                }
                let view = std::ptr::read_unaligned(p.add(8) as *const u64);
                let why = if sampler != 0 {
                    3
                } else if !st.desc_shapes.contains(&shape) {
                    4
                } else {
                    match PREFETCHED_VIEWS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&view)) {
                        None => 0,
                        Some(v) if v.contains(&(ty, layout)) => 2,
                        Some(_) => 1,
                    }
                };
                PREFETCH_MISS_WHY[why].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if why == 2 && std::env::var_os("GPU_ICD_DEBUG_G1").is_some() {
                    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
                        eprintln!("[gpu-icd] G1 debug: klucz gry ({} B) {}", key.len(), hex(key));
                        let vb = view.to_le_bytes();
                        let g = DESC_CACHE.read().unwrap_or_else(|e| e.into_inner());
                        let mut shown = 0;
                        if let Some(m) = g.as_ref() {
                            for k in m.keys().filter(|k| k.windows(8).any(|w| w == vb)) {
                                if shown < 3 {
                                    eprintln!("[gpu-icd] G1 debug: klucz cache ({} B) {}", k.len(), hex(k));
                                }
                                shown += 1;
                            }
                        }
                        eprintln!("[gpu-icd] G1 debug: kluczy w cache z tym widokiem: {shown}");
                    }
                }
            }
        }
        // Które formaty tekseli i jakie wejścia zostają na serwerze mimo syntezy (do wyboru, co dopisać do tabeli).
        if ty == crate::descsynth::UNIFORM_TEXEL_BUFFER || ty == crate::descsynth::STORAGE_TEXEL_BUFFER {
            if let Some((addr, range, format)) = crate::descsynth::texel_input_of(slots[1] as *const u8) {
                let why = if addr == 0 || range == 0 { "zerowe wejście" } else if crate::descsynth::texel_format_known(format) { "format w tabeli (uczenie/audyt/wyłączony)" } else { "format spoza tabeli" };
                *TEXEL_MISS.lock().unwrap_or_else(|e| e.into_inner()).entry((ty, format, why)).or_insert(0) += 1;
            }
        }
    }
    let query_key = query_cacheable(cmd.name).then(|| {
        let mut k = st.owner.to_le_bytes().to_vec();
        k.extend_from_slice(&bytes);
        k
    });
    if let Some(key) = &query_key {
        let hit = QUERY_CACHE.read().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(key)).cloned();
        if let Some(reply) = hit {
            let result = reply.get(..4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(VK_ERROR_INITIALIZATION_FAILED);
            let mut dec = Decoder::new(reply.get(4..).unwrap_or(&[]));
            if result < 0 || decode_out_params(cmd, args, &mut dec).is_ok() {
                let n = QUERY_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n % 5000 == 1 {
                    eprintln!("gpu-icd: zapytania o formaty obrazów z cache: {n} trafień");
                }
                return Step::Done(fail(result));
            }
        }
    }
    if cmd.name == "vkAllocateMemory" {
        if let Some(size) = gpu_vkcodec::codec::arg_uint(cmd, args, "pAllocateInfo->allocationSize") {
            let id = disp_outs.first().map(|x| x.1).unwrap_or(0);
            let mem_id = std::ptr::read_unaligned(slots[3] as *const u64);
            let _ = id;
            st.mem_sizes.insert(mem_id, size);
            let known = memory_is_cached(st, slots, cmd, args);
            let cached = known.unwrap_or(true);
            st.mem_cached.insert(mem_id, known.unwrap_or(false));
            if known == Some(false) {
                st.mem_upload.insert(mem_id);
            }
            st.stats.mem_flags.insert(mem_id, (size, LAST_MEMORY_FLAGS.load(std::sync::atomic::Ordering::Relaxed)));
            let refresh = if flags().no_refresh_uncached { cached } else { size <= REFRESH_ALWAYS_BELOW || cached };
            st.mem_refresh.insert(mem_id, refresh);
        }
    }
    if (cmd.name == "vkCreateImage" || cmd.name == "vkCreateBuffer") && slots[1] != 0 && slots[3] != 0 {
        let id = std::ptr::read_unaligned(slots[3] as *const u64);
        let key = if cmd.name == "vkCreateImage" { crate::memreq::MemReqCache::image_key(slots[1] as *const u8) } else { crate::memreq::MemReqCache::buffer_key(slots[1] as *const u8) };
        st.memreq.object_created(id, key);
    }
    if (cmd.name == "vkDestroyImageView" || cmd.name == "vkDestroySampler") && slots[1] != 0 {
        st.obj_gen.remove(&slots[1]);
    }
    if (cmd.name == "vkDestroyImage" || cmd.name == "vkDestroyBuffer") && slots[1] != 0 {
        st.memreq.object_destroyed(slots[1]);
        st.gpuw.buffer_destroyed(slots[1]);
    }
    if cmd.name == "vkCreateBuffer" && slots[1] != 0 && slots[3] != 0 {
        let id = std::ptr::read_unaligned(slots[3] as *const u64);
        let has_pnext = std::ptr::read_unaligned((slots[1] as *const u8).add(8) as *const u64) != 0;
        let usage = if has_pnext { None } else { gpu_vkcodec::codec::arg_uint(cmd, args, "pCreateInfo->usage") };
        let size = gpu_vkcodec::codec::arg_uint(cmd, args, "pCreateInfo->size").unwrap_or(0);
        st.gpuw.buffer_created(id, size, usage.map_or(u32::MAX, |u| u as u32));
    }
    note_memory_binding(st, cmd.name, slots);
    if cmd.name == "vkCreateDescriptorSetLayout" && slots[1] != 0 && slots[3] != 0 {
        st.desc.layout_created(std::ptr::read_unaligned(slots[3] as *const u64), slots[1] as *const u8);
    }
    if cmd.name == "vkCreateDescriptorPool" && slots[1] != 0 && slots[3] != 0 {
        st.desc.pool_created(std::ptr::read_unaligned(slots[3] as *const u64), slots[1] as *const u8);
    }
    if cmd.name == "vkCreateDescriptorUpdateTemplate" && slots[1] != 0 && slots[3] != 0 {
        // Identyfikator szablonu został już wpisany w pamięć aplikacji; zapamiętujemy jego wpisy.
        let id = std::ptr::read_unaligned(slots[3] as *const u64);
        st.templates.insert(id, crate::templates::parse_entries(slots[1] as *const u8));
    }
    if cmd.name == "vkDestroyDescriptorUpdateTemplate" {
        st.templates.remove(&slots[1]);
    }
    if cmd.name == "vkCreateDevice" {
        if let (Some((_, dev_id)), true) = (disp_outs.first(), slots[0] != 0) {
            // PdevObj: identyfikator zdalnej karty pod offsetem 8.
            st.device_pdev.insert(*dev_id, std::ptr::read_unaligned((slots[0] as *const u8).add(8) as *const u64));
        }
    }
    // Obiekty dyspozycyjne: aplikacja dostaje wskaźnik na obiekt ICD, a w protokole obowiązuje jego identyfikator.
    for (slot, id) in disp_outs {
        let mut disp = DispObj::new(id);
        disp.inst = st.owner;
        let obj = Box::into_raw(Box::new(disp));
        std::ptr::write_unaligned(slot, obj as u64);
        if cmd.name == "vkGetDeviceQueue" {
            let dev = IcdCtx.handle_to_wire("VkDevice", slots[0]).unwrap_or(0);
            st.queues.insert((dev, slots[1] as u32, slots[2] as u32), obj as usize);
        }
    }
    // Zwolnienie obiektów ICD po zniszczeniu (identyfikator został już zakodowany).
    if cmd.name == "vkDestroyDevice" && slots[0] != 0 {
        drop(Box::from_raw(slots[0] as *mut DispObj));
    }
    if cmd.name == "vkFreeCommandBuffers" {
        for i in 0..slots[2] as usize {
            let p = std::ptr::read_unaligned((slots[3] as *const u64).add(i));
            if p != 0 {
                drop(Box::from_raw(p as *mut DispObj));
            }
        }
    }
    if cmd.name == "vkFreeMemory" {
        st.mems.remove(&slots[1]);
        st.mem_sizes.remove(&slots[1]);
        st.mem_refresh.remove(&slots[1]);
        st.mem_cached.remove(&slots[1]);
        st.mem_upload.remove(&slots[1]);
        st.gpuw.memory_freed(slots[1]);
        st.client.forget_memory(slots[1]);
    }

    st.stats.commands += 1;
    let has_data_out = params.iter().any(|p| p.shape == Shape::Pointer && !p.is_const && p.elem != Elem::Handle && p.ptr_depth == 1);
    if force_async || (cmd.class != CmdClass::Sync && !has_data_out && cmd.ret != Ret::U64 && !is_pipeline_probe(cmd.name, slots) && !(may_fail_legitimately(cmd.name) && !speculated)) {
        st.batch.extend(bytes);
        if st.batch.len() > batch_flush() {
            st.flush();
        }
        if matches!(cmd.name, "vkCreateImageView" | "vkCreateSampler") && slots.len() >= 4 && slots[3] != 0 {
            let id = std::ptr::read_unaligned(slots[3] as *const u64);
            // Ta komenda siedzi w partii, która pójdzie jako następna ramka `Cmds`.
            st.obj_gen.insert(id, st.client.cmds_gen() + 1);
        }
        if cmd.name == "vkCreateImageView" && flags().desc_prefetch && slots.len() >= 4 && slots[3] != 0 {
            let view = std::ptr::read_unaligned(slots[3] as *const u64);
            prefetch_view_descriptors(st, slots[0], view);
        }
        return Step::Done(0);
    }
    // Droga synchroniczna: partia, potem polecenie, potem `Sync` (błąd asynchroniczny); jeden obieg po sieci.
    // Błąd z odroczonej odpowiedzi wcześniejszego oczekiwania (patrz niżej) zgłaszamy tu, przy następnym wywołaniu synchronicznym.
    let deferred_fail = crate::link::DEFERRED_FAIL.swap(0, std::sync::atomic::Ordering::Relaxed);
    if deferred_fail != 0 {
        return Step::Done(fail(deferred_fail));
    }
    // Zapytanie o deskryptor poza strumieniem sterującym (`GPU_ICD_DESC_CHAN=1`): serwer wykonuje je na wątku odczytu, gdy tylko wykona poprzedzające je polecenia
    // (np. `vkCreateImageView`), zamiast za całym pakietem poleceń; bez skanu pamięci aplikacji (deskryptor zależy tylko od obiektów GPU). Odpowiedź wraca bez blokady instancji.
    let no_chan = CHAN_RETRY.with(|c| c.replace(false));
    if cmd.name == "vkGetDescriptorEXT" && flags().desc_chan && !flags().locked_wait && !no_chan && ALLOW_CHAN.with(|c| c.get()) && st.session != 0 {
        if let Some(ch) = crate::readchan::get_for(st.session) {
            // Zależność: ramka, w której powstały obiekty z zapytania (widok, sampler); zwykle dawno wykonana, więc zapytanie nie czeka za pakietami późniejszymi.
            // Obiekt z jeszcze niewysłanej partii albo nieznany: wysyłamy partię i czekamy na ostatnią ramkę (jak wcześniej).
            let objs = crate::descsynth::image_objects_of(slots[1] as *const u8);
            let mut need: Option<u64> = Some(0);
            match &objs {
                None => need = None,
                Some(ids) => {
                    for id in ids.iter().filter(|i| **i != 0) {
                        match (st.obj_gen.get(id), need) {
                            (Some(g), Some(n)) => need = Some(n.max(*g)),
                            _ => need = None,
                        }
                    }
                }
            }
            if need.is_none_or(|g| g > st.client.cmds_gen()) && !st.batch.is_empty() {
                let data = std::mem::take(&mut st.batch);
                st.stats.cmd_bytes += data.len() as u64;
                st.stats.cmd_batches += 1;
                if st.client.send(&Request::Cmds { data }).is_err() {
                    st.lose();
                }
            }
            let after = match need {
                Some(0) => st.client.cmds_seq(0).unwrap_or_else(|| st.client.last_seq().wrapping_sub(40000)),
                Some(g) => st.client.cmds_seq(g).unwrap_or_else(|| st.client.last_seq()),
                None => st.client.last_seq(),
            };
            st.stats.roundtrips += 1;
            return Step::Pending(Pending {
                op,
                slots_ptr: slots.as_mut_ptr(),
                slots_len: slots.len(),
                pre_ids: Vec::new(),
                hot: Vec::new(),
                alloc_ctx: None,
                speculated: false,
                audited: false,
                desc_key,
                query_key: None,
                base: 0,
                sent_ok: true,
                t_recv: std::time::Instant::now(),
                submit_gen: st.submit_gen,
                shared: st.client.shared(),
                chan: Some((ch, after, bytes)),
            });
        }
    }
    // DIAGNOSTYKA, nie rozwiązanie: `GPU_ICD_DIAG_NOSCAN=1` pomija skan zapisów aplikacji przy oczekiwaniach (dane aplikacji mogą nie dotrzeć), żeby zmierzyć górną granicę zysku z usunięcia skanu spod blokady.
    static DIAG_NOSCAN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if st.scan_pending && !*DIAG_NOSCAN.get_or_init(|| std::env::var_os("GPU_ICD_DIAG_NOSCAN").is_some()) {
        let t_s = std::time::Instant::now();
        let batch_empty = st.batch.is_empty();
        st.prescan_fast = true;
        st.settle_memory();
        st.prescan_fast = false;
        let dt = t_s.elapsed().as_nanos() as u64;
        // Licznik: ile skanów przed zapytaniem zzaszło przy pustej partii poleceń (kandydaci do bezpiecznego pominięcia) i ile kosztowały.
        SCAN_Q[batch_empty as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        SCAN_Q_NS[batch_empty as usize].fetch_add(dt, std::sync::atomic::Ordering::Relaxed);
        SETTLE_NS[4].fetch_add(dt, std::sync::atomic::Ordering::Relaxed);
        SETTLE_BY[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    st.stats.query_bytes += bytes.len() as u64;
    st.stats.roundtrips += 1;
    if flags().periodic {
        let mut m = RT_BY_NAME.lock().unwrap_or_else(|e| e.into_inner());
        match m.iter_mut().find(|(n, _)| *n == cmd.name) {
            Some((_, c)) => *c += 1,
            None => m.push((cmd.name, 1)),
        }
    }
    // Po oczekiwaniu trzeba odświeżyć odwzorowane pamięci: żądania wysyłamy zaraz za `Sync`, w tym samym obiegu po sieci.
    let pre_ids: Vec<u64> = if cmd.class == CmdClass::Sync && st.gpu_dirty { st.refresh_ids() } else { Vec::new() };
    // Wszystko (zaległa partia poleceń, zapytanie, Sync i odświeżenia) idzie jednym zapisem do gniazda, czyli jednym pakietem.
    let mut reqs: Vec<Request> = Vec::with_capacity(3 + pre_ids.len());
    if !st.batch.is_empty() {
        let data = std::mem::take(&mut st.batch);
        st.stats.cmd_bytes += data.len() as u64;
        st.stats.cmd_batches += 1;
        reqs.push(Request::Cmds { data });
    }
    reqs.push(Request::Query { data: bytes });
    reqs.push(Request::Sync);
    for id in &pre_ids {
        let req = st.delta_request(*id);
        reqs.push(req);
    }
    if cmd.class == CmdClass::Sync {
        // Klucz oczekiwania: nazwa polecenia + uchwyt pierwszego semafora/ogrodzenia (VkSemaphoreWaitInfo: semaphoreCount @20, pSemaphores @24).
        let first = match cmd.name {
            "vkWaitSemaphores" | "vkWaitSemaphoresKHR" if slots.len() >= 2 && slots[1] != 0 => {
                let ps = std::ptr::read_unaligned((slots[1] as *const u8).add(24) as *const u64);
                if ps != 0 { std::ptr::read_unaligned(ps as *const u64) } else { 0 }
            }
            "vkWaitForFences" if slots.len() >= 3 && slots[2] != 0 => std::ptr::read_unaligned(slots[2] as *const u64),
            _ => 0,
        };
        crate::lazymap::LAST_WAIT_KEY.store(first ^ (cmd.name.len() as u64) << 56, std::sync::atomic::Ordering::Relaxed);
    }
    let hot: Vec<(u64, Vec<(usize, usize)>, u64)> = if hotpush() && cmd.class == CmdClass::Sync && st.gpu_dirty { st.hot_requests() } else { Vec::new() };
    for (memory, wins, _) in &hot {
        let cached = st.mem_cached.get(memory).copied().unwrap_or(true);
        reqs.push(Request::MemReadDeltaRanges { memory: *memory, ranges: wins.iter().map(|&(a, l)| (a as u64, l as u64)).collect(), cached });
    }
    let ticket = st.client.send_many(&reqs).ok();
    // Oczekiwanie na semafor bez limitu czasu wraca do gry od razu, gdy po nim nie ma czego odświeżać z serwera: serwer wykona je w kolejności strumienia
    // (przed każdym późniejszym zapisem pamięci i poleceniem), więc GPU skończy pracę, zanim cokolwiek, co gra zrobi potem, dotrze do niego; odczyty
    // leniwych pamięci (readback) idą żądaniem za oczekiwaniem w tym samym strumieniu. Wynik (sukces) i ewentualny błąd serwera odbiera następny czekający wątek.
    if cmd.class == CmdClass::Sync && cmd.name.starts_with("vkWaitSemaphores") {
        // Diagnostyka: czemu to oczekiwanie nie wraca wcześniej (0: wraca, 1: odświeżenia pamięci, 2: limit czasu poniżej progu (odpytywanie), 3: brak kontraktu).
        use std::sync::atomic::Ordering::Relaxed;
        let timeout = slots.get(2).copied().unwrap_or(0);
        let k = if !pre_ids.is_empty() || !hot.is_empty() { 1 } else if timeout < EARLY_MIN_TIMEOUT_NS { if timeout == 0 { 2 } else { 4 } } else if !contract_active() { 3 } else { 0 };
        WAIT_KIND[k].fetch_add(1, Relaxed);
    }
    if let (Some(t), true) = (ticket, cmd.class == CmdClass::Sync && pre_ids.is_empty() && hot.is_empty() && cmd.name.starts_with("vkWaitSemaphores") && slots.get(2).is_some_and(|t| *t >= EARLY_MIN_TIMEOUT_NS) && contract_active()) {
        st.client.shared().defer(t);
        if flags().sem_cache {
            sem_raise_from_wait(slots[1]);
        }
        st.stats.early_waits += 1;
        if st.gpu_dirty {
            st.wait_ticket = t;
            st.lazy_invalidate();
        }
        st.gpu_dirty = false;
        st.xfer_dirty = false;
        return Step::Done(0);
    }
    Step::Pending(Pending {
        op,
        slots_ptr: slots.as_mut_ptr(),
        slots_len: slots.len(),
        pre_ids,
        hot,
        alloc_ctx,
        speculated,
        audited,
        desc_key,
        query_key,
        base: ticket.unwrap_or(0),
        sent_ok: ticket.is_some(),
        t_recv: std::time::Instant::now(),
        submit_gen: st.submit_gen,
        shared: st.client.shared(),
        chan: None,
    })
}


/// Stan wątku, który wysłał żądanie z odpowiedzią i czeka na nią BEZ blokady instancji (patrz `link`).
pub(crate) struct Pending {
    op: u16,
    slots_ptr: *mut u64,
    slots_len: usize,
    pre_ids: Vec<u64>,
    hot: Vec<(u64, Vec<(usize, usize)>, u64)>,
    alloc_ctx: Option<(u64, Vec<u64>)>,
    speculated: bool,
    audited: bool,
    desc_key: Option<Vec<u8>>,
    query_key: Option<Vec<u8>>,
    base: u64,
    sent_ok: bool,
    t_recv: std::time::Instant,
    submit_gen: u64,
    shared: std::sync::Arc<crate::link::Shared>,
    /// Zapytanie wysłane kanałem odczytów zamiast strumieniem sterującym: (kanał, ramka zależności, zakodowane polecenie).
    chan: Option<(std::sync::Arc<crate::readchan::ReadChan>, u16, Vec<u8>)>,
}

/// Wynik pierwszej fazy wykonania polecenia: gotowa wartość albo oczekiwanie na odpowiedź serwera.
pub(crate) enum Step {
    Done(u64),
    Pending(Pending),
}

/// Odpowiedzi na żądania z `Pending`: zapytanie, `Sync` i odświeżenia pamięci (po jednej na każde).
pub(crate) struct Responses {
    q: Result<Response, gpu_renderd::client::ClientError>,
    sy: Result<Response, gpu_renderd::client::ClientError>,
    deltas: Vec<Option<Vec<u8>>>,
    hot: Vec<Option<Vec<u8>>>,
    /// Kanał odczytów odmówił: wołający powtarza polecenie zwykłą drogą (strumień sterujący).
    retry: bool,
}

impl Pending {
    /// Odbiera odpowiedzi w kolejności biletów; nie wymaga blokady instancji (to cały sens: inne wątki gry pracują w tym czasie).
    pub(crate) fn receive(&self) -> Responses {
        if let Some((ch, after, data)) = &self.chan {
            let closed = || Err(gpu_renderd::client::ClientError::Closed);
            return match ch.query(*after, data.clone()) {
                Some(d) => Responses { q: Ok(Response::Data(d)), sy: Ok(Response::Synced { error: 0 }), deltas: Vec::new(), hot: Vec::new(), retry: false },
                None => Responses { q: closed(), sy: closed(), deltas: Vec::new(), hot: Vec::new(), retry: true },
            };
        }
        if !self.sent_ok {
            let closed = || Err(gpu_renderd::client::ClientError::Closed);
            return Responses { q: closed(), sy: closed(), deltas: vec![None; self.pre_ids.len()], hot: vec![None; self.hot.len()], retry: false };
        }
        let q = self.shared.recv_at(self.base);
        let sy = self.shared.recv_at(self.base + 1);
        // Odpowiedzi na odświeżenia przychodzą zawsze, więc czytamy je od razu (także przy późniejszym błędzie), żeby nie rozsynchronizować strumienia.
        let deltas = (0..self.pre_ids.len()).map(|i| if let Ok(Response::Data(d)) = self.shared.recv_at(self.base + 2 + i as u64) { Some(d) } else { None }).collect();
        let n0 = self.base + 2 + self.pre_ids.len() as u64;
        let hot = (0..self.hot.len()).map(|i| if let Ok(Response::Data(d)) = self.shared.recv_at(n0 + i as u64) { Some(d) } else { None }).collect();
        Responses { q, sy, deltas, hot, retry: false }
    }
}

thread_local! {
    /// Ustawiane przez `forward_inner` na czas `exec_begin`: tylko ten wołający umie obsłużyć zapytanie wysłane kanałem odczytów (odbiór bez blokady i powrót do strumienia sterującego).
    static ALLOW_CHAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Ponowienie po odmowie kanału odczytów: kolejne `exec_begin` tego samego polecenia idzie zwykłą drogą.
    static CHAN_RETRY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Wykonuje polecenie w całości pod blokadą instancji (wołający już ją ma): pierwsza faza, odbiór odpowiedzi, druga faza.
///
/// # Safety
/// Jak `exec`.
pub(crate) unsafe fn exec_with(st: &mut InstState, op: u16, slots: &mut [u64], force_async: bool) -> u64 {
    match exec_begin(st, op, slots, force_async) {
        Step::Done(v) => v,
        Step::Pending(p) => {
            let r = p.receive();
            exec_finish(st, p, r)
        }
    }
}

/// Druga faza polecenia synchronicznego: obróbka odpowiedzi serwera pod blokadą instancji.
///
/// # Safety
/// `p` pochodzi z `exec_begin` tego samego wywołania, a bufor `slots` (argumenty aplikacji) nadal żyje.
pub(crate) unsafe fn exec_finish(st: &mut InstState, p: Pending, r: Responses) -> u64 {
    let Some(cmd) = COMMANDS.get(p.op as usize) else { return VK_ERROR_INITIALIZATION_FAILED as u32 as u64 };
    let slots: &mut [u64] = std::slice::from_raw_parts_mut(p.slots_ptr, p.slots_len);
    let args = slots.as_ptr() as *const u8;
    let fail = |e: i32| -> u64 { e as u32 as u64 };
    let hot_data = r.hot;
    let (speculated, audited, desc_key, alloc_ctx) = (p.speculated, p.audited, p.desc_key.clone(), p.alloc_ctx.clone());
    // Odpowiedzi na odświeżenia przyszły razem z resztą (czytane bez blokady), więc tu tylko je wpisujemy.
    let t_refresh = std::time::Instant::now();
    let mut refreshed = false;
    for (i, (id, d)) in p.pre_ids.iter().zip(r.deltas).enumerate() {
        if let Some(d) = d {
            let ta = std::time::Instant::now();
            let more = st.apply_delta(*id, &d, p.base + 2 + i as u64);
            REFRESH_APPLY_NS.fetch_add(ta.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
            if more {
                let td = std::time::Instant::now();
                st.drain_delta(*id);
                REFRESH_DRAIN_NS.fetch_add(td.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
                REFRESH_DRAINS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            refreshed = true;
        }
    }
    if refreshed {
        st.stats.refreshes += 1;
        st.stats.t_refresh_ns += t_refresh.elapsed().as_nanos() as u64;
    }
    st.stats.t_syncrecv_ns += p.t_recv.elapsed().as_nanos() as u64;
    let e = st.stats.rt_by_cmd.entry(cmd.name).or_insert((0, 0));
    e.0 += 1;
    e.1 += p.t_recv.elapsed().as_nanos() as u64;
    if cmd.name.starts_with("vkWaitSemaphores") {
        // Które wątki gry blokują się w oczekiwaniach i jak długo (nazwa wątku z /proc przy raporcie).
        extern "C" {
            fn gettid() -> i32;
        }
        let tid = unsafe { gettid() } as u32;
        let mut g = WAIT_BY_THREAD.lock().unwrap_or_else(|e| e.into_inner());
        let e = g.entry(tid).or_insert((0, 0));
        e.0 += 1;
        e.1 += p.t_recv.elapsed().as_nanos() as u64;
    }
    if let Ok(Response::Synced { error }) = r.sy {
        if error < 0 {
            st.lose();
        }
    }
    let Ok(Response::Data(d)) = r.q else {
        st.lose();
        return fail(VK_ERROR_DEVICE_LOST);
    };
    let result = d.get(..4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(VK_ERROR_DEVICE_LOST);
    let mut dec = Decoder::new(d.get(4..).unwrap_or(&[]));
    if result < 0 {
        // Raz na parę (polecenie, kod): serwer odmówił, a aplikacja widzi tylko kod wyniku (tak "Failed to create Vulkan device" nie miało przyczyny w logu).
        static SEEN: std::sync::Mutex<Vec<(&'static str, i32)>> = std::sync::Mutex::new(Vec::new());
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.contains(&(cmd.name, result)) && seen.len() < 64 {
            seen.push((cmd.name, result));
            eprintln!("gpu-icd: serwer odpowiedział na {} kodem {result}", cmd.name);
        }
    }
    if result >= 0 && decode_out_params(cmd, args, &mut dec).is_err() {
        eprintln!("gpu-icd: nie umiem odczytać odpowiedzi na {}", cmd.name);
        return fail(VK_ERROR_INITIALIZATION_FAILED);
    }
    if flags().sem_cache && result >= 0 {
        if matches!(cmd.name, "vkGetSemaphoreCounterValue" | "vkGetSemaphoreCounterValueKHR") && slots.len() >= 3 && slots[2] != 0 {
            sem_store(slots[1], std::ptr::read_unaligned(slots[2] as *const u64), true);
        } else if cmd.name.starts_with("vkWaitSemaphores") && slots.len() >= 2 {
            sem_raise_from_wait(slots[1]);
        }
    }
    if let Some(key) = p.query_key.clone() {
        let mut g = QUERY_CACHE.write().unwrap_or_else(|e| e.into_inner());
        let m = g.get_or_insert_with(Default::default);
        if m.len() >= 50_000 {
            m.clear();
        }
        m.insert(key, d.to_vec());
    }
    if cmd.ret == Ret::U64 {
        // Wartość zwracana (np. adres bufora) idzie na końcu odpowiedzi; brak = 0, czyli adres nieprawidłowy.
        return if result >= 0 { dec.get_u64().unwrap_or(0) } else { 0 };
    }
    if result >= 0 {
        memreq_store(st, cmd.name, slots);
        devreq_store(st, cmd.name, slots);
        if cmd.name == "vkGetDescriptorEXT" && slots.len() >= 4 && slots[3] != 0 && slots[2] <= DESC_CACHE_MAX_BYTES {
            if let Some((ty, address, range)) = crate::descsynth::input_of(slots[1] as *const u8) {
                let actual = std::slice::from_raw_parts(slots[3] as *const u8, slots[2] as usize);
                match st.synth.observe(ty, address, range, actual) {
                    crate::descsynth::Event::Verified => eprintln!("gpu-icd: deskryptory buforów typu {ty} liczone lokalnie (wzór potwierdzony {} odpowiedziami serwera)", crate::descsynth::LEARN_NEEDED),
                    crate::descsynth::Event::Disabled => eprintln!("gpu-icd: wzór deskryptora typu {ty} NIE zgadza się z serwerem (adres {address:#x}, zakres {range:#x}); liczenie lokalne wyłączone"),
                    crate::descsynth::Event::None => {}
                }
            }
            if let Some((address, range, format)) = crate::descsynth::texel_input_of(slots[1] as *const u8) {
                let actual = std::slice::from_raw_parts(slots[3] as *const u8, slots[2] as usize);
                // Format spoza tabeli: zapisujemy prawdziwe odpowiedzi serwera (do wyprowadzenia przesunięcia i stałej offline; nic nie jest zgadywane).
                if !crate::descsynth::texel_format_known(format) && address != 0 && range != 0 {
                    static SEEN: std::sync::Mutex<std::collections::BTreeMap<u32, u32>> = std::sync::Mutex::new(std::collections::BTreeMap::new());
                    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                    let n = seen.entry(format).or_insert(0);
                    if *n < 12 {
                        *n += 1;
                        let hex: String = actual.iter().map(|b| format!("{b:02x}")).collect();
                        eprintln!("gpu-icd: próbka teksela formatu {format}: adres {address:#x} zakres {range:#x} -> {hex}");
                    }
                }
                match st.texel.observe(address, range, format, actual) {
                    crate::descsynth::Event::Verified => eprintln!("gpu-icd: deskryptory tekseli formatu {format} liczone lokalnie (wzór potwierdzony {} odpowiedziami serwera)", crate::descsynth::LEARN_NEEDED),
                    crate::descsynth::Event::Disabled => eprintln!("gpu-icd: wzór deskryptora teksela formatu {format} NIE zgadza się z serwerem (adres {address:#x}, zakres {range:#x}); liczenie lokalne wyłączone"),
                    crate::descsynth::Event::None => {}
                }
            }
        }
        if let Some(key) = desc_key {
            desc_cache_store(key, std::slice::from_raw_parts(slots[3] as *const u8, slots[2] as usize).to_vec());
        }
    }
    if let Some((pool, layouts)) = &alloc_ctx {
        if !speculated {
            // Seria odmów z rzędu (bez żadnej udanej alokacji między nimi) to moment, w którym gra się wywala; normalny cykl to jedna odmowa
            // i reset puli. Opisujemy od trzeciej odmowy z rzędu, także dla puli nieznanej księgowości.
            static REFUSED_RUN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            static EXPLAINED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if result < 0 {
                let run = REFUSED_RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if run >= 3 && EXPLAINED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 24 {
                    eprintln!("[gpu-icd] odmowa alokacji zestawów nr {run} z rzędu ({result}): {}", st.desc.explain(*pool, layouts));
                }
            } else {
                REFUSED_RUN.store(0, std::sync::atomic::Ordering::Relaxed);
            }
            if audited && result < 0 {
                DESC_SPEC_BROKEN.store(true, std::sync::atomic::Ordering::Relaxed);
                eprintln!("[gpu-icd] audyt alokacji zestawów: serwer odmówił ({result}), choć księgowość przewidziała sukces; spekulacja WYŁĄCZONA. {}", st.desc.explain(*pool, layouts));
            }
            st.desc.after_sync(*pool, layouts, result >= 0);
        }
    }
    if result < 0 {
        // Nieudana alokacja: uchwyty wyjściowe mają być VK_NULL_HANDLE, a rozmiar pamięci nie ma być zapamiętany.
        if cmd.name == "vkAllocateDescriptorSets" && slots[1] != 0 && slots[2] != 0 {
            let n = std::ptr::read_unaligned((slots[1] as *const u8).add(24) as *const u32).min(65536) as usize;
            for i in 0..n {
                std::ptr::write_unaligned((slots[2] as *mut u64).add(i), 0);
            }
        }
        if cmd.name == "vkAllocateMemory" && slots[3] != 0 {
            let id = std::ptr::read_unaligned(slots[3] as *const u64);
            st.mem_sizes.remove(&id);
            st.mem_refresh.remove(&id);
            st.mem_cached.remove(&id);
            st.mem_upload.remove(&id);
            std::ptr::write_unaligned(slots[3] as *mut u64, 0);
        }
    }
    if cmd.class == CmdClass::Sync && result == 0 {
        // Licznik unieważnień gorących pamięci tuż przed naszym unieważnieniem: gdy różni się od tego z chwili wysyłki, inne oczekiwanie zdążyło w międzyczasie
        // unieważnić pamięć, więc nasze dane (z wcześniejszego miejsca strumienia) nie mogą być oznaczone jako świeże.
        let inv_before: Vec<Option<u64>> = p.hot.iter().map(|(m, _, _)| st.mems.get(m).and_then(|s| s.lazy.as_ref()).and_then(|r| r.inv_ticket())).collect();
        if st.gpu_dirty {
            st.wait_ticket = p.base;
            let t_inv = std::time::Instant::now();
            st.lazy_invalidate();
            INV_NS.fetch_add(t_inv.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        let t_hot = std::time::Instant::now();
        // Różnicowe odczyty gorących okien dołączone do oczekiwania: dane (zmienione strony) zawsze wpisujemy do kopii, bo serwer uznał je za dostarczone (jego
        // punkt odniesienia przesunął się); oznaczenie „świeże” i odwzorowanie w widoku aplikacji tylko, gdy odpowiedź jest kompletna i nikt w międzyczasie nie
        // zgłosił nowej pracy (jej zapisów GPU w tych danych nie ma), a unieważnienie tego oczekiwania już się odbyło.
        if !hot_data.is_empty() {
            let base = p.base + 2 + p.pre_ids.len() as u64;
            for (i, (((memory, wins, _epoch0), d), inv_b)) in p.hot.iter().zip(hot_data).zip(inv_before.iter()).enumerate() {
                let Some(d) = d else { continue };
                let Some((more, segs)) = gpu_proto::pagediff::decode_segments(&d) else { continue };
                let ticket = base + i as u64;
                if let Some(s) = st.mems.get_mut(memory) {
                    for (off, body) in &segs {
                        s.apply_at(*off as usize, body, ticket);
                    }
                }
                HOT_PUSHED_BYTES.fetch_add(segs.iter().map(|(_, b)| b.len() as u64).sum::<u64>(), std::sync::atomic::Ordering::Relaxed);
                // Świeże tylko, gdy wszystkie dotychczasowe unieważnienia pochodzą z oczekiwań wcześniejszych w strumieniu niż nasze (nasz odczyt jest od nich nowszy).
                let fresh_ok = inv_b.is_none_or(|t| t < p.base);
                if more {
                    HOT_SKIP_MORE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                } else if !fresh_ok {
                    HOT_SKIP_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if !more && fresh_ok {
                    if let Some(r) = st.mems.get(memory).and_then(|s| s.lazy.clone()) {
                        for &(a, l) in wins {
                            r.install_fresh(a, l);
                            HOT_PUSHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        HOT_APPLY_NS.fetch_add(t_hot.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        if refreshed {
            // Pamięci zostały odświeżone w tym samym obiegu co oczekiwanie. Jeśli w międzyczasie (gdy czekaliśmy bez blokady) inny wątek
            // zgłosił pracę, jego zapisy GPU nie były objęte tym odświeżeniem, więc stan "brudny" zostaje.
            if st.submit_gen == p.submit_gen {
                st.gpu_dirty = false;
                st.xfer_dirty = false;
            }
        } else {
            st.read_mapped();
        }
    }
    fail(result)
}

/// Pobranie zakresu leniwej pamięci z serwera dla wątku obsługi błędów stron (`lazymap`). Blokada instancji z limitem czasu: gdy wątek
/// aplikacji sam ją trzyma (przekazał nam wskaźnik do odwzorowanej pamięci), oddajemy stronę bez pobrania zamiast zakleszczyć grę.
fn lazy_fetch(r: &crate::lazymap::LazyRegion, off: usize, len: usize) -> bool {
    let t_span = std::time::Instant::now();
    let ok = lazy_fetch_inner(r, off, len);
    crate::timeline::span("lazy_fetch", t_span, std::time::Instant::now());
    ok
}

fn lazy_fetch_inner(r: &crate::lazymap::LazyRegion, off: usize, len: usize) -> bool {
    // DIAGNOSTYKA, nie rozwiązanie: `GPU_ICD_LAZY_FAKE=1` pomija pobranie (aplikacja widzi stare dane), żeby zmierzyć górną granicę zysku z usunięcia obiegów odczytu.
    static FAKE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *FAKE.get_or_init(|| std::env::var_os("GPU_ICD_LAZY_FAKE").is_some()) {
        return true;
    }
    let Some(inst) = (unsafe { (r.owner as *const InstanceObj).as_ref() }).or_else(state) else { return false };
    crate::watchdog::set(0, crate::watchdog::LAZY_FETCH, off as u64);
    let _wd = WdGuard;
    let t_lock = std::time::Instant::now();
    let deadline = t_lock + std::time::Duration::from_secs(3);
    let mut st = loop {
        match inst.state.try_lock() {
            Ok(g) => break g,
            Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    crate::lazymap::FETCH_TIMEOUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_micros(100));
            }
        }
    };
    use std::sync::atomic::Ordering::Relaxed;
    let t_work = std::time::Instant::now();
    crate::lazymap::FETCH_LOCK_NS.fetch_add((t_work - t_lock).as_nanos() as u64, Relaxed);
    if lazy_unlock() {
        if let Some(ch) = crate::readchan::get_for(st.session) {
            // Kanał odczytów: osobne połączenie, bez kolejki za zapisami strumienia sterującego; po błędzie wracamy do zwykłego odczytu.
            let (dep, ticket) = st.begin_chan_read(r.memory);
            drop(st);
            let mut got = Vec::new();
            let mut done = 0usize;
            let mut ok = true;
            while done < len {
                let n = (len - done).min(MEM_CHUNK);
                match ch.read(dep, r.memory, (off + done) as u64, n) {
                    Some(d) => got.push((ticket, (off + done) as u64, d)),
                    None => {
                        ok = false;
                        break;
                    }
                }
                done += n;
            }
            FETCH_CALL_NS_ADD(t_work.elapsed().as_nanos() as u64);
            let Some(mut st2) = lock_with_timeout(inst) else { return false };
            if ok {
                st2.finish_mem_read(r.memory, got);
                crate::lazymap::FETCH_WORK_NS.fetch_add(t_work.elapsed().as_nanos() as u64, Relaxed);
                return true;
            }
            // Ucieczka: ten sam odczyt strumieniem sterującym (pod tą samą blokadą, bez zwalniania jej w obiegu).
            let ok = st2.read_mem_into_shadow(r.memory, off as u64, len);
            crate::lazymap::FETCH_WORK_NS.fetch_add(t_work.elapsed().as_nanos() as u64, Relaxed);
            return ok;
        }
        // Obieg po sieci bez blokady instancji: inne wątki gry wywołują w tym czasie API, a kolejne błędy stron mogą wysyłać swoje żądania.
        let Some((shared, tickets)) = st.begin_mem_read(r.memory, off as u64, len) else { return false };
        drop(st);
        let mut got = Vec::with_capacity(tickets.len());
        let mut ok = true;
        for (t, o, n) in tickets {
            match shared.recv_at(t) {
                Ok(Response::Data(d)) if d.len() == n => got.push((t, o, d)),
                _ => ok = false,
            }
        }
        FETCH_CALL_NS_ADD(t_work.elapsed().as_nanos() as u64);
        if !ok {
            return false;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut st = loop {
            match inst.state.try_lock() {
                Ok(g) => break g,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        crate::lazymap::FETCH_TIMEOUTS.fetch_add(1, Relaxed);
                        return false;
                    }
                    std::thread::sleep(std::time::Duration::from_micros(50));
                }
            }
        };
        st.finish_mem_read(r.memory, got);
        crate::lazymap::FETCH_WORK_NS.fetch_add(t_work.elapsed().as_nanos() as u64, Relaxed);
        return true;
    }
    let ok = st.read_mem_into_shadow(r.memory, off as u64, len);
    crate::lazymap::FETCH_WORK_NS.fetch_add(t_work.elapsed().as_nanos() as u64, Relaxed);
    ok
}

/// Opis stanu połączenia do raportu watchdoga (bez blokowania: gdy blokada instancji jest zajęta, mówi o tym).
pub(crate) fn link_state() -> String {
    match state() {
        Some(inst) => match inst.state.try_lock() {
            Ok(st) => st.client.describe(),
            Err(_) => "blokada instancji zajęta (stanu połączenia nie da się odczytać bez niej)".to_string(),
        },
        None => "brak instancji".to_string(),
    }
}

#[allow(non_snake_case)]
fn FETCH_CALL_NS_ADD(ns: u64) {
    crate::lazymap::FETCH_CALL_NS.fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
}

/// Pobranie leniwe nie trzyma blokady instancji podczas obiegu po sieci (od 0.3.23 domyślnie; `GPU_ICD_LAZY_UNLOCK=0` przywraca stare zachowanie).
/// Pomiar CP (pełny ekran): 15,24 / 15,55 / 15,66 FPS wobec 14,48 / 15,08 bez (naprzemiennie), czekanie na blokadę przy pobraniach 25 s → 12 s.
fn lazy_unlock() -> bool {
    crate::tuner::lazy_unlock()
}

static FETCH_Q_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FETCH_Q_ITEMS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FETCH_Q_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Blokada instancji z limitem 3 s (jak w `lazy_fetch`): po nim `None`, żeby wątek obsługi błędów stron nigdy nie zawisł.
fn lock_with_timeout(inst: &InstanceObj) -> Option<std::sync::MutexGuard<'_, InstState>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match inst.state.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    crate::lazymap::FETCH_TIMEOUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_micros(50));
            }
        }
    }
}

static HOT_PUSHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PH_BEGIN_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PH_RECV_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PH_FINLOCK_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PH_FINISH_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PH_ITERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PH_TIMEOUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

static WAIT_BY_THREAD: std::sync::Mutex<std::collections::BTreeMap<u32, (u64, u64)>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

fn wait_by_thread_report() -> String {
    let g = WAIT_BY_THREAD.lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<(u32, u64, u64)> = g.iter().map(|(t, (n, ns))| (*t, *n, *ns)).collect();
    v.sort_by(|a, b| b.2.cmp(&a.2));
    v.iter().take(8).map(|(t, n, ns)| format!("{}#{}: {}x {} ms (śr {} µs)", std::fs::read_to_string(format!("/proc/self/task/{t}/comm")).unwrap_or_default().trim(), t, n, ns / 1_000_000, ns / 1000 / (*n).max(1))).collect::<Vec<_>>().join("; ")
}

static INV_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static HOT_APPLY_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static HOT_SKIP_MORE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static HOT_SKIP_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static HOT_PUSHED_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Oczekiwanie (Sync) niesie w tym samym obiegu RÓŻNICOWY odczyt gorących okien leniwych pamięci (serwer odsyła tylko zmienione strony); aplikacja czyta je lokalnie,
/// bez obiegu po błąd strony. Od 0.3.27 domyślnie włączone (`GPU_ICD_HOTPUSH=0` wyłącza). Pomiar CP (pełny ekran): 25,46 / 25,07 / 25,15 FPS wobec 15,50 bez (wcześniej 15,2–15,6).
fn hotpush() -> bool {
    crate::tuner::hotpush()
}

static LAZY_GATED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn lazy_xfer_gate() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("GPU_ICD_LAZY_XFER_GATE").is_some())
}

pub(crate) fn fast_commands() -> u64 {
    FAST_COMMANDS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Kończy wpis watchdoga bieżącego wątku przy każdym wyjściu z `forward`.
pub(crate) struct WdGuard;

impl Drop for WdGuard {
    fn drop(&mut self) {
        crate::watchdog::done();
    }
}

pub(crate) fn install_lazy() {
    if flags().lazy {
        crate::lazymap::set_fetch(lazy_fetch);
    }
}

// ---------- pamięć odwzorowana (lokalnie; synchronizacja z serwerem w punktach) ----------

pub unsafe extern "C" fn map_memory(_dev: u64, mem: u64, offset: u64, size: u64, _flags: u32, out: *mut *mut u8) -> i32 {
    let Some(inst) = state_of_device(_dev) else { return VK_ERROR_INITIALIZATION_FAILED };
    let mut st = lock_state(inst);
    let Some(total) = st.mem_sizes.get(&mem).copied() else { return VK_ERROR_MEMORY_MAP_FAILED };
    if offset > total || (size != u64::MAX && offset.saturating_add(size) > total) || out.is_null() {
        return VK_ERROR_MEMORY_MAP_FAILED;
    }
    if !st.mems.contains_key(&mem) {
        // Każda pamięć, która po oczekiwaniu byłaby odświeżana z serwera (HOST_CACHED albo mała), ma odczyt leniwy; pamięci bez odświeżania (duże, bez cache) nie.
        // Pamięć bez HOST_CACHED dostaje odczyt leniwy tylko na życzenie (`GPU_ICD_LAZY_ALL=1`): w Black Book (DXVK) zawieszał GPU serwera.
        let cached = st.stats.mem_flags.get(&mem).is_some_and(|&(_, fl)| fl & 0x8 != 0);
        let eligible = flags().lazy && (cached || lazy_all()) && st.mem_refresh.get(&mem).copied().unwrap_or(false) && (LAZY_MIN..=LAZY_MAX).contains(&(total as usize));
        let lazy = if eligible { Shadow::new_lazy(total as usize, mem, st.owner) } else { None };
        if lazy.is_some() {
            st.stats.lazy_memories += 1;
            if flags().periodic || flags().debug {
                eprintln!("[gpu-icd] odczyt leniwy włączony dla pamięci {mem:#x} ({} KB)", total / 1024);
            }
        }
        let sh = lazy.unwrap_or_else(|| Shadow::new(total as usize));
        st.mems.insert(mem, sh);
    }
    let Some(sh) = st.mems.get_mut(&mem) else { return VK_ERROR_MEMORY_MAP_FAILED };
    sh.mapped = true;
    if let Some(r) = &sh.lazy {
        // Po ponownym odwzorowaniu zawartość mogła się zmienić po stronie GPU.
        r.invalidate(&[(0, r.len() as u64)]);
    }
    *out = sh.app_ptr().add(offset as usize);
    0
}

pub unsafe extern "C" fn unmap_memory(_dev: u64, mem: u64) {
    if let Some(inst) = state_of_device(_dev) {
        let mut st = lock_state(inst);
        let span = st.mems.get_mut(&mem).map(|s| {
            s.mapped = false;
            (s.data.as_ptr(), s.dirty_ranges())
        });
        // Zapis z odwzorowania musi dotrzeć na serwer, bo po Unmap nie będzie już śledzony.
        if let Some((p, ranges)) = span {
            for (a, b) in ranges {
                st.send_mem(mem, a as u64, std::slice::from_raw_parts(p.add(a), b - a));
            }
        }
    }
}

unsafe fn ranges(count: u32, r: *const u8) -> Vec<(u64, u64, u64)> {
    // VkMappedMemoryRange (40 B): memory @16, offset @24, size @32.
    (0..count as usize)
        .map(|i| {
            let b = r.add(i * 40);
            (std::ptr::read_unaligned(b.add(16) as *const u64), std::ptr::read_unaligned(b.add(24) as *const u64), std::ptr::read_unaligned(b.add(32) as *const u64))
        })
        .collect()
}

pub unsafe extern "C" fn flush_ranges(_dev: u64, count: u32, r: *const u8) -> i32 {
    let Some(inst) = state_of_device(_dev) else { return VK_ERROR_INITIALIZATION_FAILED };
    let mut st = lock_state(inst);
    for (mem, off, size) in ranges(count, r) {
        let Some(sh) = st.mems.get(&mem) else { continue };
        let end = if size == u64::MAX { sh.data.len() as u64 } else { off.saturating_add(size).min(sh.data.len() as u64) };
        let part = sh.data.get(off as usize..end as usize).map(|s| s.to_vec()).unwrap_or_default();
        st.send_mem(mem, off, &part);
        if let Some(sh) = st.mems.get_mut(&mem) {
            sh.mark_synced(off as usize, end as usize);
        }
    }
    0
}

pub unsafe extern "C" fn invalidate_ranges(_dev: u64, count: u32, r: *const u8) -> i32 {
    let Some(inst) = state_of_device(_dev) else { return VK_ERROR_INITIALIZATION_FAILED };
    let mut st = lock_state(inst);
    let mut map: HashMap<u64, ()> = HashMap::new();
    for (mem, off, size) in ranges(count, r) {
        let Some(len) = st.mems.get(&mem).map(|s| s.data.len() as u64) else { continue };
        let end = if size == u64::MAX { len } else { off.saturating_add(size).min(len) };
        if st.read_mem_into_shadow(mem, off, (end - off) as usize) {
            if let Some(r) = st.mems.get(&mem).and_then(|s| s.lazy.as_ref()) {
                r.mark_fresh(off as usize, end as usize);
            }
        }
        map.insert(mem, ());
    }
    0
}

/// Wykonuje polecenie po nazwie (dla kodu ICD wydającego własne polecenia, np. swapchain). Zwraca kod wyniku.
///
/// # Safety
/// Jak `exec`.
pub(crate) unsafe fn exec_named(st: &mut InstState, name: &str, slots: &mut [u64]) -> i32 {
    match gpu_proto::meta::find_command(name) {
        Some((op, c)) if c.params().len() == slots.len() => exec(st, op, slots) as u32 as i32,
        _ => VK_ERROR_INITIALIZATION_FAILED,
    }
}

impl InstState {
    /// Właściwości pamięci zdalnej karty (`MemoryProperties2`, z pamięci podręcznej).
    pub(crate) fn query_props(&mut self, pdev: u64) -> Option<Vec<u8>> {
        self.query(pdev, gpu_proto::msg::PdFunc::MemoryProperties2, 0, 0, &[])
    }
}

/// Jak `exec_named`, ale bez czekania na wynik (polecenie trafia do partii).
///
/// # Safety
/// Jak `exec`.
pub(crate) unsafe fn exec_named_async(st: &mut InstState, name: &str, slots: &mut [u64]) -> i32 {
    match gpu_proto::meta::find_command(name) {
        Some((op, c)) if c.params().len() == slots.len() => exec_with(st, op, slots, true) as u32 as i32,
        _ => VK_ERROR_INITIALIZATION_FAILED,
    }
}

#[cfg(test)]
mod pipeline_probe_tests {
    use super::*;

    #[test]
    fn only_infos_with_the_fail_on_compile_required_flag_force_a_synchronous_create() {
        // Dwie struktury VkGraphicsPipelineCreateInfo (144 B): flagi @16.
        let mut mem = vec![0u8; 144 * 2];
        let slots = |m: &Vec<u8>| vec![1u64, 0, 2, m.as_ptr() as u64, 0, 0];
        unsafe {
            assert!(!is_pipeline_probe("vkCreateGraphicsPipelines", &slots(&mem)));
            mem[144 + 16] = 0x00;
            mem[144 + 17] = 0x01; // 0x100 w drugiej strukturze
            assert!(is_pipeline_probe("vkCreateGraphicsPipelines", &slots(&mem)));
            assert!(!is_pipeline_probe("vkCreateBuffer", &slots(&mem)));
            // Zerowy wskaźnik i absurdalna liczba nie powodują odczytu.
            assert!(!is_pipeline_probe("vkCreateGraphicsPipelines", &[1, 0, 2, 0]));
            assert!(!is_pipeline_probe("vkCreateGraphicsPipelines", &[1, 0, 1 << 40, mem.as_ptr() as u64]));
        }
    }
}

#[cfg(test)]
mod alloc_tests {
    use super::*;

    #[test]
    fn only_allocations_that_may_legitimately_fail_are_synchronous() {
        assert!(may_fail_legitimately("vkAllocateDescriptorSets"));
        assert!(may_fail_legitimately("vkAllocateMemory"));
        assert!(!may_fail_legitimately("vkAllocateCommandBuffers"));
        assert!(!may_fail_legitimately("vkCreateBuffer"));
    }
}

#[cfg(test)]
mod shadow_tests {
    use super::*;
    use gpu_proto::pagediff::PAGE;

    #[test]
    fn large_shadow_reports_only_written_pages_and_ignores_rewrites_of_the_same_bytes() {
        let mut s = Shadow::new(4 * 1024 * 1024 + 100);
        assert!(s.dirty_ranges().is_empty());
        s.data[PAGE * 10 + 1] = 7;
        s.data[PAGE * 11] = 8;
        s.data[4 * 1024 * 1024 + 50] = 9; // niepełna ostatnia strona
        assert_eq!(s.dirty_ranges(), vec![(PAGE * 10, PAGE * 12), (4 * 1024 * 1024, 4 * 1024 * 1024 + 100)]);
        assert!(s.dirty_ranges().is_empty());
        s.data[PAGE * 10 + 1] = 7; // zapis tej samej wartości: strona zapisana, treść bez zmian
        assert!(s.dirty_ranges().is_empty());
        s.data[PAGE * 10 + 1] = 1;
        assert_eq!(s.dirty_ranges(), vec![(PAGE * 10, PAGE * 11)]);
    }

    #[test]
    fn data_copied_from_the_server_into_a_large_shadow_is_not_sent_back() {
        let mut s = Shadow::new(2 * 1024 * 1024);
        s.dirty_ranges();
        s.data[PAGE * 3..PAGE * 4].fill(0x5A);
        s.mark_synced(PAGE * 3, PAGE * 4);
        assert!(s.dirty_ranges().is_empty());
    }

    #[test]
    fn small_shadow_without_kernel_tracking_still_works() {
        let mut s = Shadow::new(PAGE * 8);
        s.data[PAGE * 2] = 1;
        assert_eq!(s.dirty_ranges(), vec![(PAGE * 2, PAGE * 3)]);
    }
}

#[cfg(test)]
mod memreq_target_tests {
    use super::*;

    #[test]
    #[allow(unused_assignments)] // wartości czytane przez surowe wskaźniki, których kompilator nie śledzi
    fn dedicated_requirements_chain_is_accepted_but_other_chains_and_info_pnext_are_not() {
        let mut info = [0u64; 3]; // VkImageMemoryRequirementsInfo2: obiekt @16
        info[2] = 77;
        let mut node = [0u64; 3]; // VkMemoryDedicatedRequirements
        node[0] = STYPE_MEMORY_DEDICATED_REQUIREMENTS as u64;
        let mut out = [0u64; 5]; // VkMemoryRequirements2
        out[1] = node.as_mut_ptr() as u64;
        let slots = [1u64, info.as_ptr() as u64, out.as_mut_ptr() as u64];
        unsafe {
            let (obj, _, ded) = memreq_target("vkGetImageMemoryRequirements2", &slots).unwrap();
            assert_eq!(obj, 77);
            assert_eq!(ded, Some(node.as_mut_ptr() as *mut u8));
            // Inny typ struktury w odpowiedzi => brak cache.
            node[0] = 1_000_000_000;
            assert!(memreq_target("vkGetImageMemoryRequirements2", &slots).is_none());
            // Dalszy element w łańcuchu => brak cache.
            node[0] = STYPE_MEMORY_DEDICATED_REQUIREMENTS as u64;
            node[1] = 0xABC;
            assert!(memreq_target("vkGetImageMemoryRequirements2", &slots).is_none());
            node[1] = 0;
            // pNext w pInfo => brak cache.
            info[1] = 0x1234;
            assert!(memreq_target("vkGetImageMemoryRequirements2", &slots).is_none());
            // Wariant bez „2" i obcy command.
            let s1 = [1u64, 55, out.as_mut_ptr() as u64];
            assert_eq!(memreq_target("vkGetBufferMemoryRequirements", &s1).unwrap().0, 55);
            assert!(memreq_target("vkCreateBuffer", &s1).is_none());
        }
    }

    #[test]
    fn only_plain_command_recording_takes_the_lock_free_fast_path() {
        let idx = |name: &str| gpu_proto::meta::find_command(name).map(|(op, _)| op as usize).unwrap();
        let t = fast_table();
        for yes in ["vkCmdDraw", "vkCmdDrawIndexed", "vkCmdDispatch", "vkCmdBindPipeline", "vkCmdSetViewportWithCount", "vkCmdPipelineBarrier2", "vkCmdPushConstants"] {
            assert!(t[idx(yes)], "{yes} powinno iść szybką ścieżką");
        }
        // Wszystko, co zwraca wynik, ma obsługę w `exec` albo potrzebuje kolejności względem blokady: zwykła ścieżka.
        for no in ["vkEndCommandBuffer", "vkQueueSubmit", "vkQueueSubmit2", "vkCreateBuffer", "vkGetDescriptorEXT", "vkAllocateMemory", "vkWaitForFences", "vkResetCommandPool", "vkUpdateDescriptorSets"] {
            assert!(!t[idx(no)], "{no} nie może iść szybką ścieżką");
        }
        // Żadne polecenie szybkiej ścieżki nie ma specjalnej obsługi po nazwie w `exec` (te zaczynają się od innych przedrostków).
        for (op, c) in COMMANDS.iter().enumerate() {
            if t[op] {
                assert!(c.name.starts_with("vkCmd") || matches!(c.name, "vkBeginCommandBuffer" | "vkResetCommandBuffer"), "{}", c.name);
            }
        }
    }

    #[test]
    fn transfer_write_commands_are_marked_and_draws_are_not() {
        let t = xfer_table();
        let on = |n: &str| COMMANDS.iter().position(|c| c.name == n).map(|i| t[i]).unwrap_or_else(|| panic!("brak {n}"));
        for n in ["vkCmdCopyBuffer", "vkCmdCopyBuffer2", "vkCmdFillBuffer", "vkCmdUpdateBuffer", "vkCmdCopyImageToBuffer2", "vkCmdCopyQueryPoolResults", "vkCmdExecuteCommands", "vkCmdBuildAccelerationStructuresKHR"] {
            assert!(on(n), "{n}");
        }
        for n in ["vkCmdDraw", "vkCmdDrawIndexed", "vkCmdBindPipeline", "vkCmdDispatch", "vkCmdPipelineBarrier2", "vkCmdWriteTimestamp", "vkBeginCommandBuffer", "vkQueueSubmit"] {
            assert!(!on(n), "{n}");
        }
    }

    #[test]
    fn commands_of_one_command_buffer_keep_their_order_when_recorded_on_two_threads() {
        // vkd3d-proton: wątek A nagrywa część bufora, wątek B resztę i zamyka go; polecenia A nie mogą wyprzedzić End z wątku B.
        let cb = std::sync::Arc::new(DispObj::new(7));
        let a = { let cb = cb.clone(); std::thread::spawn(move || { cb.push(&[1, 2]); cb.push(&[3]); }) };
        a.join().unwrap();
        let b = { let cb = cb.clone(); std::thread::spawn(move || { cb.push(&[4]); cb.take() }) };
        assert_eq!(b.join().unwrap(), vec![1, 2, 3, 4], "polecenia z obu wątków w kolejności nagrywania");
        assert!(cb.take().is_empty());
        // Bufory różnych buforów poleceń są niezależne; próg opróżnienia.
        let other = DispObj::new(8);
        assert!(!other.push(&[9]));
        assert!(other.push(&vec![0u8; LOCAL_FLUSH_BYTES]));
        assert!(cb.take().is_empty());
    }

    #[test]
    fn lazy_shadow_tracks_writes_made_through_the_app_view() {
        const PAGE: usize = 4096;
        let Some(mut s) = Shadow::new_lazy(PAGE * 64, 77, 0) else {
            eprintln!("POMINIĘTO: brak userfaultfd MINOR dla shmem");
            return;
        };
        assert!(s.dirty_ranges().is_empty());
        // SAFETY: zapisy w granicach widoku aplikacji.
        unsafe {
            *s.app_ptr().add(PAGE * 3 + 5) = 9;
            *s.app_ptr().add(PAGE * 10) = 1;
        }
        assert_eq!(s.dirty_ranges(), vec![(PAGE * 3, PAGE * 4), (PAGE * 10, PAGE * 11)]);
        assert_eq!(s.data[PAGE * 3 + 5], 9, "widok własny widzi zapis aplikacji");
        assert!(s.dirty_ranges().is_empty(), "po odczycie stan jest czysty");
    }

    #[test]
    fn an_older_response_never_overwrites_a_newer_one_on_the_same_page() {
        const PAGE: usize = 4096;
        let mut s = Shadow::new(PAGE * 4);
        // Nowsza odpowiedź (bilet 7) wpisała stronę 1, potem przychodzi starsza (bilet 5): strona zostaje z nowszą treścią.
        s.apply_at(PAGE, &[7u8; PAGE], 7);
        s.apply_at(PAGE, &[5u8; PAGE], 5);
        assert!(s.data[PAGE..PAGE * 2].iter().all(|&b| b == 7), "starsza odpowiedź nie cofa strony");
        // Odpowiedź obejmująca strony 0-1: strona 0 (nikt jej nie wpisał) dostaje dane, strona 1 zostaje z nowszymi.
        s.apply_at(0, &[6u8; PAGE * 2], 6);
        assert!(s.data[..PAGE].iter().all(|&b| b == 6));
        assert!(s.data[PAGE..PAGE * 2].iter().all(|&b| b == 7));
        // Równy lub wyższy bilet nadpisuje; zakres niewyrównany do strony działa na części stron.
        s.apply_at(PAGE + 100, &[9u8; 50], 8);
        assert!(s.data[PAGE + 100..PAGE + 150].iter().all(|&b| b == 9));
        assert_eq!(s.data[PAGE + 99], 7);
        assert_eq!(s.data[PAGE + 150], 7);
        // Bilet 0 działa (wersja = bilet + 1): pierwsza odpowiedź w ogóle na świeżej stronie.
        s.apply_at(PAGE * 3, &[1u8; 16], 0);
        assert!(s.data[PAGE * 3..PAGE * 3 + 16].iter().all(|&b| b == 1));
    }

    #[test]
    fn unused_pointers_of_write_descriptor_sets_are_zeroed_per_descriptor_type() {
        let mk = |ty: u32| {
            let mut w = vec![0u8; 64];
            w[36..40].copy_from_slice(&ty.to_le_bytes());
            for (i, at) in [40usize, 48, 56].into_iter().enumerate() {
                w[at..at + 8].copy_from_slice(&(0xDEAD_0000u64 + i as u64).to_le_bytes());
            }
            w
        };
        let ptrs = |w: &[u8]| [40usize, 48, 56].map(|at| u64::from_le_bytes(w[at..at + 8].try_into().unwrap()) != 0);
        assert_eq!(ptrs(&sanitize_descriptor_writes(&mk(6))), [false, true, false], "UBO: tylko pBufferInfo");
        assert_eq!(ptrs(&sanitize_descriptor_writes(&mk(7))), [false, true, false], "SSBO");
        assert_eq!(ptrs(&sanitize_descriptor_writes(&mk(1))), [true, false, false], "obraz z samplerem: tylko pImageInfo");
        assert_eq!(ptrs(&sanitize_descriptor_writes(&mk(4))), [false, false, true], "widok bufora: tylko pTexelBufferView");
        assert_eq!(ptrs(&sanitize_descriptor_writes(&mk(1_000_138_000))), [true, true, true], "typ z rozszerzenia bez zmian");
        // Dwa zapisy w tablicy: każdy traktowany osobno.
        let mut two = mk(6);
        two.extend(mk(3));
        let out = sanitize_descriptor_writes(&two);
        assert_eq!((ptrs(&out[..64]), ptrs(&out[64..])), ([false, true, false], [true, false, false]));
    }

    #[test]
    fn begin_and_reset_command_buffer_use_the_lock_free_path_and_other_lifecycle_commands_do_not() {
        let t = fast_table();
        let on = |n: &str| t[COMMANDS.iter().position(|c| c.name == n).unwrap()];
        assert!(on("vkBeginCommandBuffer") && on("vkResetCommandBuffer") && on("vkCmdDraw"));
        // Koniec nagrywania opróżnia bufor do wspólnej partii pod blokadą (kolejność w strumieniu), a wykonanie buforów wtórnych zależy od serwera.
        for n in ["vkEndCommandBuffer", "vkCmdExecuteCommands", "vkQueueSubmit", "vkAllocateCommandBuffers", "vkResetCommandPool"] {
            assert!(!on(n), "{n}");
        }
    }

    #[test]
    fn diff_runs_finds_changed_lines_merges_small_gaps_and_handles_a_short_tail() {
        let prev = vec![0u8; 64 * 10 + 20];
        let mut cur = prev.clone();
        assert!(diff_runs(&cur, &prev, &[]).is_empty(), "identyczne: nic do wysłania");
        cur[0] = 1; // linia 0
        cur[64 * 2 + 5] = 1; // linia 2 (luka 1 linia = 64 B <= 128: scalone z linią 0)
        cur[64 * 9] = 1; // linia 9 (daleko: osobny fragment)
        cur[64 * 10 + 19] = 1; // niepełna linia na końcu (20 B)
        assert_eq!(diff_runs(&cur, &prev, &[]), vec![(0, 64 * 3), (64 * 9, 64 * 10 + 20)]);
        // Luka większa niż RUN_MERGE_GAP rozdziela fragmenty.
        let mut far = prev.clone();
        far[0] = 1;
        far[64 * 4] = 1; // luka 3 linie = 192 B > 128
        assert_eq!(diff_runs(&far, &prev, &[]), vec![(0, 64), (64 * 4, 64 * 5)]);
        // Zakres wymuszony (strona bez znanej treści serwera) idzie w całości, także gdy jest identyczny z kopią (np. same zera).
        assert_eq!(diff_runs(&prev, &prev, &[(64, 64 * 3)]), vec![(64, 64 * 3)]);
        assert_eq!(diff_runs(&far, &prev, &[(64 * 8, 64 * 9)]), vec![(0, 64), (64 * 4, 64 * 5), (64 * 8, 64 * 9)]);
    }

    /// Model serwera i klienta: pamięć serwera zaczyna od śmieci, klient od zer; losowe zapisy aplikacji, zmiany po stronie GPU (odczyt wpisuje je klientowi)
    /// i wysyłki fragmentów. Po każdej wysyłce serwer musi mieć dokładnie to, co klient, na wszystkich wysłanych stronach.
    #[test]
    fn runs_keep_the_server_identical_to_the_client_under_random_writes_and_gpu_changes() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut rnd = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        const PAGES: usize = 24;
        let len = PAGES * 4096 - 700; // niepełna ostatnia strona
        let mut server: Vec<u8> = (0..len).map(|_| rnd(256) as u8).collect(); // śmieci
        let mut shadow = vec![0u8; len];
        let mut prev = vec![0u8; len];
        let mut prev_ok = vec![false; len.div_ceil(4096)];
        let mut sent_pages = vec![false; len.div_ceil(4096)];
        for _ in 0..400 {
            match rnd(3) {
                0 => {
                    // aplikacja zapisuje kilka bajtów (często zera) w losowych miejscach
                    for _ in 0..rnd(6) + 1 {
                        let (a, n) = (rnd(len), rnd(300) + 1);
                        let zero = rnd(2) == 0;
                        for v in &mut shadow[a..(a + n).min(len)] {
                            *v = if zero { 0 } else { rnd(256) as u8 };
                        }
                    }
                }
                1 => {
                    // GPU zmienia stronę, klient ją odczytuje (apply_at): kopia i flaga nadążają
                    let p = rnd(PAGES);
                    let (a, b) = (p * 4096, ((p + 1) * 4096).min(len));
                    for v in &mut server[a..b] {
                        if rnd(3) == 0 {
                            *v = rnd(256) as u8;
                        }
                    }
                    shadow[a..b].copy_from_slice(&server[a..b]);
                    prev[a..b].copy_from_slice(&server[a..b]);
                    prev_ok[p] = true;
                    sent_pages[p] = true;
                }
                _ => {
                    // wysyłka kawałka o losowych stronach
                    let p0 = rnd(PAGES);
                    let p1 = (p0 + 1 + rnd(6)).min(PAGES);
                    let (base, end) = (p0 * 4096, (p1 * 4096).min(len));
                    let chunk = shadow[base..end].to_vec();
                    let (runs, raw) = plan_runs(&chunk, base, &mut prev, &mut prev_ok);
                    let mut at = 0;
                    for (o, l) in runs {
                        server[o as usize..o as usize + l as usize].copy_from_slice(&raw[at..at + l as usize]);
                        at += l as usize;
                    }
                    assert_eq!(at, raw.len());
                    sent_pages[p0..p1].fill(true);
                    for p in p0..p1 {
                        let (a, b) = (p * 4096, ((p + 1) * 4096).min(len));
                        assert_eq!(server[a..b], shadow[a..b], "strona {p} po wysyłce różni się między serwerem a klientem");
                    }
                }
            }
        }
        for (p, sent) in sent_pages.iter().enumerate() {
            if *sent {
                let (a, b) = (p * 4096, ((p + 1) * 4096).min(len));
                assert_eq!(prev[a..b], server[a..b], "kopia poprzedniej treści strony {p} nie odpowiada serwerowi");
            }
        }
    }

}

#[cfg(test)]
mod audit_period_tests {
    #[test]
    fn audit_period_backs_off_from_64_to_2048() {
        assert_eq!(super::audit_period(0), 64);
        assert_eq!(super::audit_period(127), 64);
        assert_eq!(super::audit_period(128), 128);
        assert_eq!(super::audit_period(640), 2048);
        assert_eq!(super::audit_period(1_000_000), 2048);
    }
}

#[cfg(test)]
mod sem_cache_tests {
    use super::*;

    #[test]
    fn cached_semaphore_value_is_monotonic_and_every_fourth_read_without_change_goes_to_the_server() {
        let sem = 0xFEED_0001;
        assert!(sem_cache_try(sem).is_none(), "pierwszy odczyt idzie do serwera");
        sem_store(sem, 10, true);
        assert_eq!(sem_cache_try(sem), Some((10, true)), "pierwszy odczyt z cache zleca odświeżenie");
        assert_eq!(sem_cache_try(sem), Some((10, false)), "odświeżenie już w locie");
        sem_store(sem, 7, false);
        assert_eq!(sem_cache_try(sem), Some((10, false)), "niższa wartość nie obniża licznika");
        assert!(sem_cache_try(sem).is_none(), "po trzech odczytach bez zmiany idzie blokująco");
        sem_store(sem, 12, true);
        assert_eq!(sem_cache_try(sem), Some((12, true)), "wzrost zeruje licznik odczytów i odblokowuje następne odświeżenie");
    }

    #[test]
    fn a_failed_refresh_forces_the_next_read_to_the_server() {
        let sem = 0xFEED_0002;
        sem_store(sem, 5, true);
        assert!(sem_cache_try(sem).is_some());
        sem_refresh_failed(sem);
        assert!(sem_cache_try(sem).is_none());
    }
}
