# Fork.11 — Record audio + transkrip rapat (Fase C+B)

Status: kode inti + panel + wiring integrasi akhir selesai dan teruji
synthetic (live tap di media loop, panel di call view, lifecycle
leave/disconnect/error/plugin-off, setting whisper-cli+model). Belum ada
bukti live lawan Discord asli. Versi tidak diubah, tidak ada upload.

## Yang dibangun

| File | Isi |
| --- | --- |
| `crates/voice/src/record.rs` (baru) | `Recorder`: manual start saja, sumber Sendiri/Room/Terpisah per peserta, WAV PCM16 48 kHz mono lokal, nama `rapat-<channel>-<tag>[-<peserta>]-<YYYYMMDD-HHMMSS>.wav`, padding silence agar file per-peserta sejajar sample, late joiner dibuat saat frame pertama, stop otomatis `on_voice_left()`, plafon ukuran anti-overflow WAV, hapus file sekali klik. |
| `crates/rencord/src/plugins/meeting_transcript.rs` (baru, terdaftar di `plugins/mod.rs`, off by default) | `Session`: manual on, filter peserta, atribusi dari stream pemilik (bukan tebakan), segment timestamp per pembicara, ringkasan keputusan/tugas ditandai mesin, keyword alert termasuk nama sendiri, ekspor markdown, hapus semua. Gerbang STT sebagai data (`STT_GATE`), trait `SttEngine`, `NoEngine` jujur, `ExternalWhisperCpp`, impor file WAV (downmix + resample 48k→16k lokal). |
| `apps/rustcord/src/ui/record_panel.rs` (baru, terdaftar di `ui/mod.rs`) | Panel: indikator titik merah hanya menyala setelah koordinator konfirmasi rekaman jalan, pilihan sumber terkunci saat merekam, toggle noting manual, checkbox peserta, keyword, impor file + pilih pembicara, status engine selalu terlihat, ringkasan + transkrip, hapus sekali klik. Semua klik keluar sebagai `PanelAction`; panel tidak pernah memalsukan state. |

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
- Live per-peserta menunggu keputusan produk: unduh model small opsional
  (±190 MB q5_1) atas persetujuan user, atau tetap impor-file saja.
  `Session::ingest` sudah siap menerima teks per stream kapan pun engine
  live diputuskan.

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
5. **Setting engine** (belum ada UI-nya): dua path opsional
   (whisper-cli, model ggml) di setting plugin/app; kosong = `NoEngine`.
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
