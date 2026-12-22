# Rejestr pomysłów optymalizacyjnych i wyników (prior art)

Każdy pomysł, który może dać korzyść w *jakimkolwiek* scenariuszu (klient, łącze, gra), jest tu zapisany z datą, hipotezą, sposobem pomiaru i wynikiem
(także negatywnym). Wpisy powstają przed wdrożeniem, a wyniki są dopisywane w kolejnych commitach; historia git jest dowodem chronologii.
Licencja projektu: FSL-1.1-ALv2 (od 0.3.0).

Format: **ID — pomysł** (data pomysłu, autor/źródło) · hipoteza · pomiar · status/wynik.

## Cel i kontekst (2026-11-19)

Klientem docelowym jest słaby komputer (Celeron/Pentium/stary laptop bez karty graficznej); mocny klient z własnym GPU nie potrzebuje zdalnego. Procesor klienta jest budżetem:
każdy pomiar raportujemy także jako zużycie CPU klienta na klatkę. Gry, w których CPU klienta jest sufitem, dokumentujemy jako granicę. Docelowo: współdzielenie GPU serwera
przez kilku klientów (S1 niżej).

- **S1 — współdzielenie GPU serwera przez kilku klientów** (2026-11-19, user) · Do zmierzenia: równoległe sesje NVENC (limit sterownika), VRAM przy kilku sesjach i po rozłączeniu,
  uczciwość szeregowania (FPS każdego klienta przy dwóch grach naraz), łącze serwera. Test: dwie gry naraz (minipc + DESKTOP). · Status: do zmierzenia po przyjściu karty 2,5G do DESKTOPA.

## Kodowanie zapisów pamięci

- **C1 — zstd w trybie "fast" (poziomy ujemne) z prefiksem lustra** (2026-11-18, Claude, w trakcie konsultacji z DeepSeek) · Hipoteza: na słabym kliencie z szybkim
  łączem (minipc N6000, 2,5 GbE) kodowanie z prefiksem zachowuje niskie bajty na łączu (~7 GB vs 16 GB LZ4), a poziom -3..-7 obniża koszt CPU
  do poziomu LZ4. · Pomiar: `GPU_ICD_ZSTD_LEVEL=-1|-3|-5|-7` (bez `GPU_ICD_MEM_LZ4`), Rise of the Tomb Raider, min. 2 przebiegi, FPS + bajty na łączu + CPU wątków frame.
  · Status: **zmierzone -3: 14,47 FPS, hipoteza niepotwierdzona** (Run 42); wniosek: przewagę LZ4 daje brak lustra, nie szybkość kompresora. C1b (zstd -3 bez prefiksu) zmierzone w Run 43: gorsze (Syria 10,6); LZ4 pozostaje najlepsze na N6000 (Run 44, Syria 15,1). Przyczyna przewagi LZ4 nie jest rozpoznana.
- **C2 — zastąpienie `lz4_flex` kompresorem C lz4 / trybem fast** (2026-11-18, Claude) · Hipoteza: niższy koszt CPU przy podobnym współczynniku. · Status: do zmierzenia offline.
- **C3 — kodek różnic bez kompresji (XOR + RLE, SIMD)** (2026-11-18, DeepSeek v4-pro, wariant) · Wcześniejszy pomiar offline (Run 30, 2026-11-0x): XOR+zstd1 o 10-50% gorszy od zstd z prefiksem
  w rozmiarze; nie zmierzono jeszcze kosztu CPU samego XOR+RLE. · Status: do zmierzenia offline (rozmiar i ns/MB).
- **C4 — adaptacyjny regulator kodeka (histereza wg kolejki wysyłki i CPU)** (2026-11-18, DeepSeek + user) · Zalążek: `GPU_ICD_RAW_BELOW` (Run 36-40: bez zysku
  przy progu 2/16 MB). · Status: wymaga lepszego sygnału (wykorzystanie łącza w oknie, nie sama kolejka).

- **C5 — trwała pamięć podręczna zawartości** (ZMIERZONE w obrębie sesji 2026-11-19: trafienia 3-32% bajtów, oszczędność 3-26% względem LZ4; między sesjami/klientami jeszcze niezmierzone)
- *(opis pierwotny)* C5 — trwała pamięć podręczna zawartości (adresowana hashem) na serwerze, wspólna dla sesji i klientów** (2026-11-19, Claude, z danych: 62% wysyłanych bajtów
  identyczne z poprzednio wysłanym w to samo miejsce; ~35% stron to duplikaty wcześniej wysłanych) · Hipoteza: dla zasobów powtarzanych między klatkami, uruchomieniami gry i klientami
  (tekstury, geometria, shadery) klient wysyła najpierw hash strony/zakresu, a serwer odpowiada "mam" albo "wyślij"; drugie uruchomienie i drugi klient oszczędzają bajty i CPU kompresji
  (współdzielenie GPU: S1). Ryzyko: kolizje (użyć 128-bitowego hasha), pamięć/dysk serwera. · Pomiar: offline na nagraniu zapisów (odsetek zakresów już widzianych w poprzedniej
  sesji tej samej gry; `crates/gpu-icd/examples/recstat.rs` jako baza). · Status: do zmierzenia.

## Klatki i dekodowanie

- **V1 — konwersja NV12->BGRA przez VA-API VPP na iGPU klienta** (2026-11-18, DeepSeek) · Hipoteza: -3..5% CPU klienta. · Status: do zrobienia.
- **V2 — szybsza konwersja NV12->BGRA na CPU (auto-wektoryzacja)** (2026-11-18, kod: DeepSeek flash) · Wynik: 8,7 -> 5,6 ms/klatkę 1080p na N6000, bit w bit. · Status: **wdrożone** (0.3.13).

## Architektura i system (każdy pomysł ma test; "odrzucone" wolno wpisać dopiero po wyniku)

- **A1 — pipeline bez blokady instancji (etapy capture/encode/send, kolejki SPSC)** (2026-11-18, DeepSeek) · Wysokie ryzyko poprawności, więc najpierw pomiar górnej granicy zysku:
  z istniejących liczników (trzymanie blokady 41 s, w tym skan `PAGEMAP_SCAN` 23-24 s, na ~220 s przebiegu) wyliczyć, ile czasu ściany da się odzyskać przy idealnym
  zrównolegleniu (prawo Amdahla), potem prototyp za przełącznikiem z włączonym audytem lustra (pełne porównanie pamięci co N klatek, 0 przeoczeń). · Status: do zmierzenia.
- **A2 — prefetch / diff deskryptorów** (2026-11-18, DeepSeek) · Pomiar: liczba chybień cache deskryptorów na grę (TR: 4330 obiegów/przebieg, Cyberpunk: >20 000 przed zawieszeniem)
  razy 250 µs = górna granica zysku; prototyp: wysyłka szablonu przy tworzeniu PSO. · Status: do zmierzenia.
- **A3 — spekulatywne zwalnianie semaforów** (2026-11-18, DeepSeek) · Ryzyko poprawności, dlatego test w **trybie cienia**: klient przewiduje wynik i zapisuje przewidywanie,
  ale nadal czeka na serwer; zliczamy trafienia i pomyłki. Dopiero przy 0 pomyłek na wielu grach rozważamy działanie na przewidywaniu (z audytem). Uwaga: częściowo już istnieje
  ("oczekiwania zwrócone wcześniej" dla vkd3d, ~105 tys. na przebieg Cyberpunka). · Status: do zbudowania (tryb cienia).
- **A4 — soft-dirty (`clear_refs` + bit 55 pagemap) zamiast `PAGEMAP_SCAN`** (2026-11-18, DeepSeek) · Zmierzone (`docs/measurements/2026-11-18-scan`): soft-dirty 25-30x wolniejszy
  od `PAGEMAP_SCAN` na N6000 i na Ryzenie; przy THP=always nadmiarowe strony (granulacja 2 MiB). · Status: **zmierzone, gorsze od obecnej metody**.
- **A5 — userfaultfd write-protect** (2026-11-18, DeepSeek) · To jest dokładnie nasza obecna metoda (`memtrack.rs`: uffd WP_ASYNC + `PAGEMAP_SCAN`); najszybsza z czterech zmierzonych
  (hash 300-400x, memcmp 150-300x wolniejsze). · Status: **wdrożone od dawna; potwierdzone pomiarem**.
- **A10 — węższy skan: tylko zakresy, które mogą być zmienione, i/lub rzadziej** (2026-11-18, Claude, z wyniku A4/A5) · Koszt skanu `PAGEMAP_SCAN` rośnie z rozmiarem obszaru
  (~0,5 µs/MiB); w grze ok. 0,9 ms x ~5 na klatkę pod blokadą instancji (23 s z 220 s przebiegu). Pomiar: rozkład rozmiarów zakresów w skanach `take_dirty_all` vs rzeczywiście zmienione
  strony w grze (nowy licznik `GPU_ICD_SCANSTAT`), potem prototyp skanujący tylko "gorące" zakresy. · Status: **zmierzone w TR (Run 45)**: 76% obszaru gorące, zysk <=23% skanu (~1,5% klatki); w TR niewarte, do sprawdzenia w innych grach. Nowy trop: 652 µs/skan w grze vs 136 µs w mikrobenchmarku, czyli ~500 µs pracy poza samym `ioctl` (rozbić na składniki).
- **R1 — model decyzyjny trybu: remoting vs strumień (gra liczona na serwerze)** (2026-11-19, user) · Strumień jako zapas, gdy przewidywany FPS remotingu spada poniżej progu; wejścia: klasa klienta, gra, łącze; uczony na pomiarach z tego repo. Koszt: gra na dysku serwera. Istnieje trasa `GPU_ICD_ROUTE=auto` (lokalna vs zdalna). · Status: do zaprojektowania.
- **A6 — wysyłka `MSG_ZEROCOPY` / io_uring** (2026-11-18, DeepSeek) · Mikrobenchmark (`tools/microbench/zc`), kabel 2,5G minipc->serwer, 2 GB na próbę, CPU = user+sys procesu:
  `write` 0,27-0,41 s/GB vs `MSG_ZEROCOPY` 0,03-0,10 s/GB (5-10x mniej) przy ramkach >= 512 KB, przepustowość równa (~290 MB/s); przy 64 KB zerocopy wolniejsze (249 vs 292 MB/s).
  Dla ~16-35 GB na przebieg to oszczędność ok. 5 s CPU (~0,5% mocy minipc): **mały zysk, nie tłumaczy 17% jądra z profilu**. io_uring niezmierzone. · Status: zmierzone, wdrożenie niskiego priorytetu (tylko dla dużych ramek).
- **A7 — pula buforów zamiast świeżych alokacji w wątku wysyłki** (2026-11-18, Claude, z profilu: `clear_pages` i `rep_movs` w `gpu-icd-send`) · Pomiar: perf przed/po. · Status: do zrobienia.
- **A8 — sortowanie zakresów różnic przed pakowaniem** (2026-11-18, DeepSeek) · Pomiar offline na nagraniu zapisów (rozmiar po kodowaniu, liczba ramek). · Status: do zmierzenia.
- **A9 — VPP na iGPU dla NV12->BGRA** (patrz V1).

## Druga runda konsultacji (2026-11-19: DeepSeek v4-pro z rozumowaniem, gpt-oss na .11; qwen3.8 w toku)

Nic nie jest tu odrzucone; każdy pomysł ma plan pomiaru albo uwagę, czego brakuje do testu.

- **C5 (potwierdzone niezależnie)** — trwały cache zawartości po hashu: DeepSeek zgłosił go jako pomysł #1, gpt-oss jako #1 w innym sformułowaniu; mój wpis C5 powstał z danych (62% bajtów identycznych z poprzednio wysłanymi).
- **C6 — historia wersji strony i polecenie "rewind"** (ZMIERZONE 2026-11-19: trafienia 1,5-5,5% przy K=8, w TR nieopłacalne) (DeepSeek #2) · Serwer trzyma 4-8 ostatnich wersji gorących zakresów; gdy strona wraca do wcześniejszej treści (podwójne/potrójne buforowanie, cykliczne uniformy),
  klient wysyła numer wersji zamiast danych. · Pomiar offline na nagraniu zapisów: odsetek zakresów równych jednej z K poprzednich wersji tego samego zakresu (K=2,4,8). · Status: do zmierzenia.
- **C7 — słownik zstd wytrenowany na zapisach gry** (WDROŻONE za wyłącznikiem 2026-11-19: `GPU_ICD_DICT=<plik .dict>` po stronie klienta, `GPU_RENDERD_DICT_DIR` (domyślnie `~/gpu-hub/dicts`) po stronie serwera, nowa wiadomość `MemWriteZstdDict` (tag 23); do zmierzenia w grze: FPS, bajty, CPU) (ZMIERZONE 2026-11-19, `docs/measurements/2026-11-19-recwhat`: 17,2% surowych vs LZ4 33,6%, +42% CPU kodowania; kandydat do wdrożenia dla klientów z wolnym łączem) (z gpt-oss #2, przeformułowany: "kompresja predykcyjna dla typowych formatów") · Słownik per gra lub per format (uniformy, wierzchołki), trenowany offline na nagraniu,
  wysyłany raz na sesję. · Pomiar offline: rozmiar i koszt CPU z słownikiem vs bez. · Status: do zmierzenia.
- **A11 — skanuj tylko zasoby użyte w danym submicie** (DeepSeek #5) · Ryzyko: bindless/descriptor buffer ukrywa referencje. Test w trybie cienia: zbierz zbiór pamięci użytych przez polecenia submitu
  (bind buforów, deskryptory, adresy BDA) i policz, ile zakresów zapisanych przez aplikację leży POZA tym zbiorem (do bezpieczeństwa musi być 0 na wielu grach). · Status: do zbudowania (tryb cienia).
- **A10b — strefy gorące/zimne z rzadkim skanem pełnym jako siatką bezpieczeństwa** (DeepSeek #4) · Dane TR: 76% obszaru gorące, zysk <=23%; do sprawdzenia w innych grach (Run 45).
- **R2 — D3D11/D3D12 zdalnie (przeniesienie DXVK/vkd3d na serwer)** (DeepSeek #7) · Duża zmiana architektury. Górna granica zysku z naszych danych: wątki DXVK (`dxvk-cs` ok. 41% rdzenia, `dxvk-queue` ok. 10-13%)
  to ok. 20% CPU procesu na N6000; strumień wyższego poziomu miałby też mniej bajtów i obiegów. Pomiar do zrobienia przed decyzją: udział DXVK+sterownika w CPU klienta w kilku grach, rozmiar strumienia
  wywołań D3D11 (np. z `WINEDEBUG`/apitrace) vs obecny strumień Vulkana. · Status: do zmierzenia (studium wykonalności).
- **A12 — pamięć podręczna powtarzalnych sekwencji poleceń i odtwarzanie na serwerze** (DeepSeek #8) · Pomiar: odsetek klatek, których znormalizowana sekwencja `vkCmd*` powtarza się z poprzednich N klatek
  (wymaga nagrania strumienia poleceń, jeszcze nie mamy). · Status: do zmierzenia.
- **V3 — H.265/HEVC dla klatek zamiast H.264** (gpt-oss #8) · Nie dla CPU, tylko dla jakości przy tym samym bitrate ("bez utraty jakości"). Pomiar: PSNR/SSIM i CPU dekodowania VA-API na iGPU N6000 dla obu kodeków. · Status: do zmierzenia.
- **V1/V2 (ponownie)** — iGPU klienta do konwersji i innych prostych operacji (DeepSeek #9); VPP już w rejestrze.
- **Zgłoszone przez gpt-oss, bez możliwości testu w obecnej architekturze (bez wniosku o wartości):** przeniesienie fizyki gry na serwer (gra jest czarną skrzynką, brak dostępu do logiki), RDMA/RoCE (wymaga innych kart sieciowych),
  "dynamic batching" na serwerze (zmienia semantykę kolejności rysowania, więc najpierw osobna analiza poprawności), key/delta-frame (to robi już kodek H.264), tryb "klient wysyła tylko wejście" (to tryb strumieniowy R1).

## Znalezione i naprawione marnotrawstwo (z profilu)

- **P1 — `eval_len` parsował to samo wyrażenie długości z `vk.xml` przy każdym zakodowanym parametrze** (2026-11-19, Claude, z profilu `perf`: `StrSearcher::new` 1,17% próbek w `dxvk-cs`
  + 0,34% w `dxvk-queue`, `eval_len` 0,55%). Poprawka: normalizacja i tokenizacja raz na wyrażenie (pamięć podręczna per wątek w `gpu-vkcodec/src/len.rs`); bit w bit ta sama semantyka (testy kodeka i klienta przechodzą). Pomiar efektu: A/B na minipc. · Status: wdrożone, pomiar w toku.
- **P2 — przetwarzanie pamięci po skanie to 60% czasu skanu** (2026-11-19, Claude, z rozbicia Run 46): `ioctl PAGEMAP_SCAN` 13,9 s (121 µs x 114 tys. wywołań), przetwarzanie zakresów w pamięciach (`changed_within`, skróty stron) 22,2 s
  (535 tys. wejść po 41 µs). Haszowanie samo to tylko ~1,9% próbek, więc większość to coś innego (odczyty rozproszonych stron aplikacji?). · Status: do rozbicia dalej.

## Wyniki zmierzonych eksperymentów

- 2026-11-18, minipc N6000: LZ4 zamiast zstd = +6 FPS w Tomb Raiderze (14-17,5 -> ~20 FPS); surowe zapisy przy pustej kolejce = brak zysku (ponad łącze w ciężkich scenach).
  Szczegóły: `docs/measurements/2026-11-05-rottr/README.md`, Runs 35-41.

- **G1 — spekulacyjny `vkGetDescriptorEXT` po utworzeniu widoku obrazu** (2026-11-19, Claude) · Dane: TR scena 3, 184 pytań o deskryptory po 16 ms = 3 s na 15 s; Cyberpunk 17,7 tys. pytań typu SAMPLED_IMAGE po ok. 370 µs. Hipoteza: dosłanie żądania w tej samej partii co `vkCreateImageView` (odpowiedź do cache) usuwa czekanie wątku gry. · Status: do wdrożenia i zmierzenia (liczba chybień, odstępy oddania p95 w scenie 3).
- **G2 — bufor wyrównujący wyświetlanie klatek** (2026-11-19, Claude) · Wygładza odstępy wyświetlenia kosztem ok. 1 klatki opóźnienia; nie usuwa nierówności wytwarzania. · Status: do zmierzenia po G1.
- **G3 — lokalny licznik semaforów (`vkGetSemaphoreCounterValue` z ostatniej znanej wartości + odświeżanie w tle)** (2026-11-20, Claude + DeepSeek v4-pro + gpt-oss .11) · Dane: Cyberpunk DESKTOP, 26,5 tys. wywołań po 1,85 ms = 49 s w przebiegu (ok. 8 ms na klatkę). Schemat: odpowiedź = max(ostatnia znana wartość, target spełniony early-return), odświeżenie asynchroniczne (odroczona odpowiedź) z limitem w locie, synchronicznie gdy gra czeka lub po kilku odczytach bez zmiany. · Status: do wdrożenia i zmierzenia.
  **Do zmierzenia, nie rozstrzygnięte:** DeepSeek twierdzi, że stara (niska) wartość może spowodować błąd przy ponownym użyciu command allocatora w vkd3d; moje rozumowanie mówi, że niska wartość tylko opóźnia (konserwatywna), ale to NIE jest zmierzone. Test: aplikacja z wieloma semaforami timeline (wątek podbija wartość, wątek odczytuje), kontrola monotoniczności i braku głodu; w grze: porównanie z trybem bez cache (czas klatki, liczba błędów walidacji/device lost) i liczba pętli odpytujących (CPU).
  **G1 — wynik w Cyberpunku (2026-11-20, DESKTOP):** wysłano 92 874 zapytań spekulacyjnych, wszystkie w cache, a zapytań do serwera nie ubyło (42,8 tys.). Diagnostyka chybień typu 2/3: widok nieznany 1, inny kształt 2, **ten sam kształt 31 016**, sampler≠0 0, nowy kształt 0. Wniosek: vkd3d tworzy widok i pyta o deskryptor natychmiast, więc odpowiedź spekulacyjna nie zdąży wrócić (RTT ok. 1 ms); G1 nie pomaga w tej grze (13,85 FPS vs 13,53 bez G1). Aby ukryć te zapytania trzeba je obliczać lokalnie (synteza deskryptorów obrazów jak dla buforów, `descsynth`) albo odpowiadać bez czekania i poprawiać zawartość po stronie serwera; oba warianty do zmierzenia.

## Konsultacja 2026-11-20 (DeepSeek v4-pro, gemma4:26b, gpt-oss na .11) – wnioski do pomiaru
- Kolejność wg DeepSeeka i gemma4: B (skan tylko gorących) → A (wątek odczytu + push) → C (tokeny deskryptorów); gpt-oss zgodny co do listy, ale bez własnych liczb (jego "z 578 MB do kilku MB" bez pomiaru, "dirty-bit pagemap" to to, co już mamy).
- gemma4: gorące/zimne przez `mprotect(PROT_READ)` + obsługa SIGSEGV zamiast drugiego uffd. **Do zmierzenia**: Wine używa SIGSEGV do własnych wyjątków (ryzyko konfliktu), ale nie odrzucamy bez próby; alternatywa to uffd synchroniczny na zimnych blokach.
- DeepSeek, czwarta dźwignia: dwie klatki w locie (zwiększenie inflight; GPU serwera ~10%). **Do zmierzenia** (wpływ na opóźnienie wejścia).
- gemma4, czwarta dźwignia: "split rendering" = vkd3d/budowanie list poleceń i deskryptorów na serwerze, klient jako cienki tłumacz (zgodne z wcześniejszym kandydatem: vkd3d po stronie serwera dla słabych klientów). Największa zmiana architektury; **do zmierzenia** po B i A.
- Tokeny deskryptorów: wspólny warunek audytu to tryb suchy (serwer porównuje token z realnym deskryptorem), zanim cokolwiek zostanie włączone.

## B (skan tylko gorących bloków): pomiar lokalności i przegląd protokołu – 2026-11-20
- Lokalność (Cyberpunk, 89 tys. skanów, bloki 1 MiB): zapisane kiedykolwiek 521, w >=1% skanów 59, średnio 2,3 bloku na skan, zbiór gorący w ostatnich 20/100/500 skanach: 20/39/118 bloków. Zapisy są lokalne, skan samego zbioru gorącego byłby 5–15× tańszy (szac. +12–17% FPS).
- **Pułapka synchroniczna na zimnych blokach NIE nadaje się dla zwykłego klienta (zmierzone, tools/uffdtest w scratchpadzie, jądro 7.2):** uffd z `UFFD_USER_MODE_ONLY` (jedyny dozwolony bez uprawnień, `vm.unprivileged_userfaultfd=0`) w trybie synchronicznym WP zwraca **EFAULT z `read()` do strony chronionej**; tryb jądrowy wymaga uprawnień (`userfaultfd(...)` bez flagi → EPERM). Wine czyta pliki do buforów aplikacji przez `read()`, więc zimny blok z pułapką mógłby popsuć grze odczyt. Wariant z pułapką wymagałby `sysctl vm.unprivileged_userfaultfd=1` albo CAP_SYS_PTRACE; zostaje jako opcja dla zainstalowanego klienta, do zmierzenia.
- Propozycja DeepSeeka "skanuj po 64 bloki na klatkę" **odpada z powodów poprawności** (zapis w zimnym bloku wykryty po kilku klatkach = nieaktualne dane na serwerze); jego przegląd wyścigów potwierdza też luki UNREGISTER→REGISTER (okno bez ochrony) i radzi mniejsze bloki (64–128 KiB) przy awansie.
- Zamiast tego (poprawne z konstrukcji): **skan równoległy** (E): `PAGEMAP_SCAN` na rozłącznych zakresach równolegle (blokada odczytu mmap), skraca czas na ścieżce krytycznej 0,9 ms → ok. 0,25 ms przy 4 wątkach, bez zmiany semantyki; kosztem CPU w innych rdzeniach (budżet słabego klienta: sterowane flagą, do zmierzenia).
- `crates/gpu-icd/src/hotset.rs`: księgowość gorących/zimnych (5 testów) zostaje do wariantu z uprawnieniami.

## Wyniki 2026-11-20 (odczyt leniwy) i następny krok

Pomiary (docs/measurements/2026-11-19-desktop/README.md, sekcja „Odczyt leniwy”): profil perf pokazał, że klatka CP jest ograniczona opóźnieniem obiegów, nie CPU
(dispatchery gry kręcą się w pętli oczekiwania); 58 tys. pobrań leniwych/przebieg po ok. 1,8 ms to tylko 17 różnych okien po 64 KB. Zmierzone i bez zysku FPS:
flush odpowiedzi odczytu na serwerze, większe okno, pobranie z wyprzedzeniem po stronie klienta (gorzej: 9,2 FPS), zawężenie unieważnień do buforów docelowych kopii (−10% pobrań).

Następny krok (do zmierzenia, nie odrzucony): **push z serwera przy zakończeniu pracy GPU** — klient raz zgłasza serwerowi listę gorących okien (pamięć, offset, długość; z logu
`GPU_ICD_FETCHLOG` jest ich ok. 17), a serwer dołącza ich zawartość (z deltą względem poprzedniej wersji) do odpowiedzi na oczekiwanie fence/semafora. Błąd strony po stronie klienta
znajduje wtedy dane już lokalnie (bez obiegu). Klient-side prefetch przegrał wyścig, bo startuje dopiero po powrocie oczekiwania; push na serwerze startuje w chwili zakończenia GPU
i podróżuje razem z odpowiedzią. Wymaga zmiany protokołu (nowa wiadomość `SetHotWindows`, rozszerzona odpowiedź oczekiwania) i testów kolejności z serwerem pipeline'owym.

## 2026-11-22: osobny kanał dla dużych zapisów pamięci (zapytania za zapisami w kolejce TCP)
Plan i kryteria sukcesu/porażki: [`DESIGN-bulk-channel.md`](DESIGN-bulk-channel.md). Zmierzony średni koszt kolejki to ok. 0,4 ms na klatkę (górna granica zysku +1-3% FPS), ale ogon (zapytania 30-95 ms w fazie ładowania, klatki > 60 ms) może się poprawić; najpierw sprawdzić tańszą hipotezę (backpressure kolejki trzymany pod blokadą instancji), potem budować. Niewdrożone.

- **W1 — 32-bitowa wersja ICD (i686) dla gier 32-bitowych** (2026-12-22, Claude) · Powód: Tomb Raider 2013 GOTY (`TombRaider.exe` 32-bit) nie startuje przez ICD: 32-bitowy loader Vulkana (DXVK) nie widzi 64-bitowego ICD. Dotyczy też innych starych gier (np. DX9 przez DXVK). · Plan: cel `i686-unknown-linux-gnu`, osobny manifest `VK_DRIVER_FILES` dla 32 bitów, zgodność protokołu/layoutów wskaźników (u64 w protokole, ale `usize` w kodzie ICD). Pomiar: Tomb Raider 2013 natywnie 198 FPS. · Status: do zrobienia.
