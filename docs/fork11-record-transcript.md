# Fork.11 — Record audio + transkrip rapat (Fase C+B)

Status: kode inti + panel + wiring integrasi akhir selesai dan teruji
synthetic (live tap di media loop, panel di call view, lifecycle
leave/disconnect/error/plugin-off, setting whisper-cli+model). Fork.13
menambah install engine in-app atas persetujuan eksplisit, tombol
Record & transcribe, pencarian transkrip, pertanyaan/timeline/rekap di
panel. Belum ada bukti live lawan Discord asli, dan unduhan engine asli
belum pernah dijalankan. Tidak ada upload.

## Yang dibangun

| File | Isi |
| --- | --- |
| `crates/voice/src/record.rs` (baru) | `Recorder`: manual start saja, sumber Sendiri/Room/Terpisah per peserta, WAV PCM16 48 kHz mono lokal, nama `rapat-<channel>-<tag>[-<peserta>]-<YYYYMMDD-HHMMSS>.wav`, padding silence agar file per-peserta sejajar sample, late joiner dibuat saat frame pertama, stop otomatis `on_voice_left()`, plafon ukuran anti-overflow WAV, hapus file sekali klik. |
| `crates/rencord/src/plugins/meeting_transcript.rs` (baru, terdaftar di `plugins/mod.rs`, off by default) | `Session`: manual on, filter peserta, atribusi dari stream pemilik (bukan tebakan), segment timestamp per pembicara, ringkasan keputusan/tugas ditandai mesin, keyword alert termasuk nama sendiri, ekspor markdown, hapus semua. Gerbang STT sebagai data (`STT_GATE`), trait `SttEngine`, `NoEngine` jujur, `ExternalWhisperCpp`, impor file WAV (downmix + resample 48k→16k lokal). |
| `apps/rustcord/src/ui/record_panel.rs` (baru, terdaftar di `ui/mod.rs`) | Panel: indikator titik merah hanya menyala setelah koordinator konfirmasi rekaman jalan, pilihan sumber terkunci saat merekam, toggle noting manual, checkbox peserta, keyword, impor file + pilih pembicara, status engine selalu terlihat, ringkasan (keputusan/tugas/pertanyaan) + rekap panggilan + timeline per pembicara + transkrip dengan pencarian, hapus sekali klik. Semua klik keluar sebagai `PanelAction`; panel tidak pernah memalsukan state. |
| `crates/rencord/src/plugins/whisper_install.rs` | Inti install engine opt-in: plan ter-pin (whisper.cpp b5907 zip 9.168.428 byte dari GitHub + model small q5_1 190.085.487 byte dari Hugging Face, total 199.253.915 byte, MIT, SHA-256 ter-pin), teks persetujuan, token consent hanya dari konfirmasi user, unduh ke `.part` dengan plafon ukuran + verifikasi hash, allowlist ekstrak `Release/whisper-cli.exe` + `*.dll`, manifest terakhir sebagai penanda terpasang, batal/error membersihkan staging. |
| `apps/rustcord/src/whisper_wire.rs` (baru, terdaftar di `main.rs`) | Wiring app untuk inti di atas: transport reqwest (runtime current-thread, streaming per chunk ke sink, cek batal tiap chunk, error polos tanpa URL) dan pembaca ZIP minimal (EOCD + central directory, stored + deflate via flate2, hanya entry ter-plan ke `part_dest`, verifikasi ukuran persis; zip64/enkripsi/metode lain ditolak jujur). |
| `apps/rustcord/src/voice_call.rs` (koordinator) | Resolusi engine: terpasang in-app di `<config>/whisper` dulu, lalu path setting, lalu `NoEngine`. Install jalan di thread kerja dengan progress bersama + tombol batal, dipoll saat panel digambar. Record & transcribe: stop manual, keluar voice, maupun plugin dimatikan memicu batch `transcribe_files` atas file per-peserta dari rekaman itu saja; hasil masuk sesi (noting dinyalakan lagi terlihat bila sempat berhenti), kegagalan per file dilaporkan apa adanya. |

Privasi: tidak ada auto-start di API mana pun (`start_manual` satu-satunya
pintu, dinamai untuk klik eksplisit), keluar voice selalu menghentikan
rekaman dan noting, semua file lokal, tidak ada jaringan di ketiga file.

Ukuran file: WAV 48 kHz mono 16-bit = ±345 MB/jam/file. Mode per-peserta
mengalikan itu; panel memperingatkan sebelum mulai.

## Gerbang STT Bahasa Indonesia (keputusan: tidak bundel engine)

| Model | Disk | RAM | WER Indonesia (FLEURS, bicara baca bersih) | Vonis |
| --- | ---: | ---: | ---: | --- |
| whisper tiny (ggml) | 75 MiB | ±273 MB | 51,7% | Ditolak — separuh kata salah |
| whisper base (ggml) | 142 MiB | ±388 MB | 33,1% | Ditolak — sepertiga kata salah |
| whisper small (ggml) | 466 MiB | ±852 MB | 16,3% (uji campuran spontan ±30,9%) | Tidak dibundel — installer +466 MB dan transkrip live butuh satu stream per peserta di atas call + game |
| vosk small | ±50 MB | ±300 MB | — | Ditolak — tidak ada model Bahasa Indonesia resmi |

Sumber: tabel 13 paper Whisper (WER FLEURS per bahasa/ukuran); evaluasi
Indonesia 2024 (IDSV, whisper-small 30,87% WER campuran, 40,66% spontan
informal); ukuran file/RAM ggml whisper.cpp (tiny 75, base 142, small
466 MiB; small-q5_1 ±190 MB); daftar bahasa Vosk (Indonesia tidak ada).
CPU whisper.cpp small di desktop modern ±5–6× realtime untuk satu stream
batch — cukup untuk file, bukan untuk N peserta live bersamaan secara
bertanggung jawab di PC yang juga menjalankan game.

Konsekuensi jujur yang sudah masuk kode:

- Default engine = `NoEngine`. Panel menampilkan alasannya, tombol impor
  nonaktif, dan tidak ada teks transkrip yang dikarang.
- Jalur yang benar-benar jalan: impor file rekaman → bila user memasang
  whisper.cpp (`whisper-cli`) + model ggml sendiri, `ExternalWhisperCpp`
  menjalankannya lokal penuh (argumen tetap, tanpa shell), bahasa `id`.
  File per-peserta = atribusi pasti; file room dicatat atas pembicara yang
  user pilih di panel, dan itu terlihat di UI.
- Keputusan produk diambil (fork.13): model small q5_1 diunduh opsional
  in-app, hanya sesudah user membaca teks persetujuan penuh (199 MB,
  sumber GitHub + Hugging Face, MIT, folder tujuan) dan mengklik
  Confirm download. Klik Install pertama hanya menampilkan teks itu;
  tidak ada unduhan diam-diam. Transkrip tetap batch sesudah rekaman
  berhenti (Record & transcribe) atau impor file, bukan live per stream.

## Wiring koordinator (sudah disambungkan; catatan persisnya)

Yang disambungkan pada integrasi akhir:

1. **`crates/voice/src/lib.rs`**: tambah `pub mod record;`
   (setelah itu `cargo test -p voice record` menjalankan test di file).
2. **Tap frame** (semua `[f32; 960]`, 20 ms, 48 kHz mono; `at_sample`
   = posisi frame pada clock sesi rekaman, kelipatan 960):
   - own mic (sesudah efek/AGC, sebelum encode): `recorder.push_own(at, frame)`
   - room mix (frame hasil mix yang diputar): `recorder.push_room(at, frame)`
   - per peserta (frame hasil decode tiap user, sebelum mix/gain):
     `recorder.push_participant(&Participant { user_id, name }, at, frame)`
   - tick 20 ms walau sepi: `recorder.advance_clock(at + 960)` agar
     elapsed dan padding late-joiner jujur.
   - Tap hanya boleh memanggil `push_*`; tidak ada jalur lifecycle yang
     boleh memanggil `start_manual`.
3. **Lifecycle voice**: setiap leave/disconnect/kick/error yang mengakhiri
   call memanggil `recorder.on_voice_left()` dan `session.on_voice_left()`
   lalu `panel.on_voice_left()`; plugin dimatikan →
   `recorder.stop(StopReason::PluginOff)`.
4. **Panel ↔ backend**: simpan `RecordPanel` di state voice panel, gambar
   dengan `ui::record_panel::record_panel(ui, theme, &mut panel)`, lalu
   eksekusi `PanelAction`:
   - `StartRecording { source }` → petakan `SourceChoice` ke
     `voice::record::RecordSource`, bangun `RecordConfig` (folder rekaman
     user, nama channel, `started_unix_secs` + offset lokal dari clock
     app), `start_manual(...)`; sukses → `panel.confirm_recording(...)`
     (indikator baru menyala di sini), gagal → `panel.recording_failed(...)`.
   - `StopRecording` → `recorder.stop(Manual)` →
     `panel.recording_stopped(nama_file, catatan)`.
   - `StartTranscript { filter, keywords }` → `session.start_manual(
     TranscriptConfig { filter, keywords, own_name, .. })`;
     `StopTranscript` → `session.stop()`. Checkbox berubah saat noting
     jalan → `session.reconfigure(...)`.
   - `ImportFile { path, speaker }` → di thread kerja (bukan UI):
     `meeting_transcript::import_file(&mut session, &engine, &path,
     &speaker, "id")`, hasil masuk `panel.segments/alerts/summary`.
     Engine dipilih dari setting user (path whisper-cli + model);
     tanpa setting → `NoEngine` dan `panel.engine` apa adanya.
   - `DeleteAll` → `Recorder::delete_files(&finished)` +
     `session.delete_all()` + hapus markdown bila ada.
   - `SaveNotes` → tulis `session.render_markdown(channel)` di folder
     rekaman.
   - Peserta panel disinkronkan dari roster voice (nama + id);
     `panel.segments/alerts/summary` disegarkan dari `session` tiap ada
     ingest baru.
5. **Setting engine**: dua path opsional (whisper-cli, model ggml) di
   setting plugin; kosong = `NoEngine` kecuali engine in-app terpasang.
   Jangan unduh model diam-diam.

## Bukti test (synthetic, host ini)

- `cargo test -p rencord meeting_transcript`: 10/10 lolos — filter/off
  tidak menyimpan, atribusi pemilik stream, ringkasan keputusan/tugas +
  assignee, keyword alert nama (bukan substring), hapus, NoEngine jujur,
  impor 48k→16k dengan fake engine, parsing JSON whisper.cpp, adapter
  eksternal melawan script whisper-cli palsu, registrasi plugin sekali +
  off by default.
- `record.rs` (belum terdaftar di `lib.rs`, diuji via harness
  `rustc --test` yang meng-include file): 6/6 lolos — header/durasi WAV
  persis (2 dtk = 96.000 sample), nama file channel+waktu lokal, sumber
  sendiri mengabaikan frame lain, padding silence + late joiner sejajar,
  tabrakan nama tidak menimpa, plafon ukuran truncate tanpa korup,
  stop lifecycle `on_voice_left` idempotent, hapus file.
- CPU record (optimized, AMD EPYC host ini, disk tmp): room 60 dtk audio
  = 11 ms proses; 8 peserta × 60 dtk = 154 ms. Di bawah 0,3% satu core
  realtime untuk 8 file sekaligus.
- Panel: logika state teruji di unit test file, tetapi `cargo check
  -p rustcord` di host ini terhalang `gdk-3.0` tidak ada (Linux) dan
  `lib.exe` tidak ada (target windows-msvc) — panel belum ter-typecheck
  di dalam app. API egui/Button/Theme yang dipakai dicocokkan manual ke
  pemakaian existing; koordinator wajib compile app sekali saat wiring.

## Risiko / belum terbukti

- Belum ada bukti live lawan Discord asli: tap frame, clock sesi, dan
  roster peserta adalah wiring koordinator di atas.
- Transkrip live belum ada engine-nya (keputusan gerbang di atas);
  mengklaim sebaliknya adalah bohong. Yang jalan: rekaman penuh +
  transkrip dari file dengan engine eksternal user.
- Ringkasan keputusan/tugas adalah heuristik kata kunci ID/EN; ditandai
  mesin di UI dan markdown, bisa meleset dua arah.
- WAV besar (±345 MB/jam/file); belum ada kompresi Opus/FLAC dan belum
  ada peringatan sisa disk selain plafon per file.
- Nama peserta dari Discord masuk nama file sesudah sanitasi; dua peserta
  bernama sama dibedakan suffix tabrakan, bukan id.

## Fork.13 — install engine, Record & transcribe, panel lengkap

- **Install dua langkah.** Bila engine tidak tersedia, panel menampilkan
  ringkasan (199 MB / 199253915 bytes, whisper.cpp dari GitHub + model
  small q5_1 dari Hugging Face, MIT, folder `<config>/whisper`) dan
  tombol Install. Klik itu hanya menampilkan teks persetujuan penuh
  dari `InstallPlan::consent_text`; tombol Confirm download adalah
  satu-satunya jalur yang memanggil `grant_consent()` dan memulai
  unduhan, Batal tidak mengunduh apa pun. Progress bar menampilkan
  persen, MB terunduh/total, dan state (mengunduh/memverifikasi/
  mengekstrak/memasang/selesai/dibatalkan/gagal + alasan). Tombol
  Cancel install membatalkan lewat `CancelFlag`; staging `.part`
  dibersihkan inti install.
- **Resolusi engine** di koordinator: engine in-app terpasang
  (manifest + ukuran terverifikasi `is_installed`) menang, lalu path
  whisper-cli + model dari setting plugin, lalu `NoEngine` jujur.
  Impor file memakai resolusi yang sama.
- **Record & transcribe** satu klik: sumber dipaksa terpisah per
  peserta, noting dinyalakan, flag auto dipasang; tombol stop menjadi
  "Stop & transcribe". Stop manual, keluar voice, dan plugin
  dimatikan sama-sama menjalankan batch `transcribe_files` di thread
  kerja atas file per-peserta (`user_id` Some) dari rekaman yang baru
  berhenti itu saja — bukan semua file lama. Batch kedua antre di
  belakang batch yang jalan. Hasil di-ingest ke sesi (noting
  dinyalakan lagi dengan config yang sama bila keluar voice sempat
  mematikannya); status menyebut jumlah segmen dan kegagalan per file
  (nama + file + alasan). Flag auto selalu dibersihkan sesudah stop,
  termasuk saat start gagal atau tidak ada file per peserta.
- **Panel**: pencarian transkrip memfilter segmen yang ditampilkan
  (contains case-insensitive pada teks/nama + hitungan cocok; pencarian
  word-ish inti tetap yang dipakai markdown), ringkasan menampilkan
  pertanyaan selain keputusan/tugas, baris rekap (durasi, peserta,
  total bicara, overlap, jeda hening panjang, hitungan
  keputusan/tugas/pertanyaan, kata kunci teratas), dan baris timeline
  per pembicara (detik bicara, persen, giliran, terpanjang, overlap).
  `SaveNotes` markdown sudah memuat rekap/timeline/pertanyaan dari inti.
- **DeleteAll** membatalkan impor dan batch auto yang jalan (hasilnya
  dibuang, tidak menghidupkan catatan terhapus) tetapi tidak
  membatalkan install dan tidak menghapus engine terpasang; status
  mengatakannya eksplisit. Menghapus folder `<config>/whisper` adalah
  cara melepas engine.

Bukti fork.13 (synthetic, host ini): `cargo test -p rencord --
meeting_transcript whisper_install` 26/26 lolos. Test unit
`whisper_wire` 3/3 lolos lewat harness crate terpisah yang meng-include
file aslinya (zip synthetic stored + deflate hanya entry ter-plan,
penolakan enkripsi/metode 12/zip64/ukuran bohong, transport batal
tanpa jaringan). Test panel (dua klik install, Record & transcribe,
search) ada di file-nya tetapi belum ter-compile di dalam app karena
`cargo check -p rustcord` di host Linux ini berhenti di build script
`gdk-sys` (`gdk-3.0` tidak ada) sebelum mencapai kode app; keempat file
yang disentuh lolos parse rustfmt.
Belum terbukti: unduhan asli 199 MB dari GitHub/Hugging Face, ekstrak
zip rilis asli, whisper-cli hasil install benar-benar mentranskrip,
dan seluruh alur di Discord asli. Itu butuh build Windows + klik nyata.
