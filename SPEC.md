# SPEC — rust-ntrip-caster

> Status: v1 (disetujui lewat chat 2026-12-09), v2 (permintaan user 2026-12-11: pengganti InaCORS tanpa ubah aplikasi)
> Lokasi: `D:\Developments\rust-ntrip-caster`

## 1. Objective

Caster NTRIP sendiri di satu EC2 (region Jakarta) untuk ±20 base RTK di kebun
Kalimantan Timur & Tengah, dipakai Phone RTK di Terestria sebagai pengganti /
pelengkap InaCORS.

```
Emlid / base lain ──push NTRIP (v1 SOURCE / v2 POST)──▶ caster :2101 ──GET──▶ Terestria (RTKLIB, NTRIP v1)
                                                         │
                         Django gis-backend ◀── cek login (POST /mobile/loginldap/)
                                                         │
                               Admin ──HTTPS (Caddy)──▶ UI status :8080
```

Keputusan user:

| Topik | Keputusan |
|---|---|
| Akses rover | **Semua user yang bisa login Terestria** boleh memakai semua base, dengan user dan password Terestria yang sama. Tidak ada akun NTRIP terpisah. |
| Pindah dari InaCORS | Di Terestria cukup **ganti host** (port 2001 dan mountpoint `Nearest-rtcm3` sama), lalu masuk dengan akun Terestria. |
| Data base | Bisa diambil per **rentang waktu**, tidak terpaku berkas per jam. |
| UI monitoring | **Halaman di caster sendiri**, login admin terpisah dari Django. |
| Notifikasi | Tidak ada di v1. |
| Data base | **Bebas** (nama/kode sendiri di file config), tidak terkait estate Django. |

## 2. Fitur v1

### Caster NTRIP
- Base push: NTRIP v1 `SOURCE <password> /<mount>` dan v2 `POST /<mount>` + Basic
  auth (body boleh `Transfer-Encoding: chunked`). Password per base (hash di config).
- Koneksi base baru untuk mountpoint yang sama **menggantikan** yang lama (Emlid
  sering reconnect saat sinyal putus; koneksi lama bisa masih menggantung).
- Rover: `GET /<mount>` + Basic auth. Balasan v1 `ICY 200 OK` (RTKLIB) atau v2
  `HTTP/1.1 200 OK` bila klien mengirim `Ntrip-Version: Ntrip/2.0`.
- Sourcetable (`GET /` atau mountpoint tak dikenal) **tanpa login**: baris
  `Nearest-rtcm3` (`nmea=1`, selalu ada) lalu base yang sedang online beserta
  koordinatnya (`nmea=0`, `solution=0`).
- **`Nearest-rtcm3`**: caster memilih base online terdekat dari GGA pertama rover.
  - Koneksi diterima dulu (`ICY 200 OK`), data mulai setelah GGA datang.
  - Base putus: ditunggu 30 s, lalu pindah ke base online terdekat berikutnya tanpa
    memutus rover. Tidak ada base online: koneksi tetap terbuka, data menyusul.
  - Pindah karena jarak hanya bila base lain lebih dekat ≥ 5 km **dan** ≥ 20 %
    (aturan yang sama dengan Terestria).
- Setiap mulai mengirim dari suatu base, pesan posisi base (1005/1006) terakhir dikirim
  **lebih dulu**, supaya rover tidak memakai observasi dengan posisi base yang salah.
- Mendengarkan di port 2101 dan 2001 (port InaCORS).
- Mountpoint base yang terdaftar tetapi offline: login tetap diperiksa dulu.
- Rover mengirim GGA → caster mencatat jarak rover ke base (bukan posisinya).
- Pembatasan brute force: IP dengan ≥10 login gagal dalam 5 menit ditolak 5 menit.

### Login rover lewat Django
*(Mengubah keputusan v1: password Terestria sekarang dipakai langsung, seperti akun InaCORS.)*
- Caster mengirim user + password ke `POST <django.login_url>` (endpoint login Terestria yang
  sudah ada). `200` dengan `token` = diterima; `400/401/403` = ditolak; lainnya = layanan
  login sedang bermasalah. Token dibuang, tidak disimpan atau dicatat.
- `login_url` wajib HTTPS (kecuali loopback). Redirect tidak diikuti.
- **Hasil diingat di memori saja** sebagai hash dengan salt acak per proses:
  - diterima: berlaku 1 jam, lalu dicek ulang. Bila Django tidak bisa dihubungi, tetap
    berlaku sampai 24 jam sejak terakhir diterima;
  - ditolak: user + password yang sama tidak dikirim lagi ke Django selama 10 menit
    (RTKLIB menyambung ulang terus), dan paling banyak 4 password berbeda per user per
    10 menit. Ini mencegah akun LDAP kantor terkunci.
- Django/LDAP mati dan user belum dikenal: `503`, bukan `401`, supaya aplikasi tidak
  menganggap password salah.
- **Risiko yang diterima:** NTRIP port 2001/2101 tidak terenkripsi, jadi password kantor
  lewat tanpa enkripsi di jaringan yang dilalui HP.
- Config boleh berisi rover statis (`[[rover]]`) untuk uji / cadangan.

### Monitoring (UI caster)
Per base:
- Status: `online` / `stalled` (terhubung, tak ada data > 10 s) / `offline` / `never` (belum pernah connect sejak start).
- Umur data terakhir, laju data (B/s), jenis pesan RTCM & frekuensinya.
- Jumlah satelit per konstelasi (dari MSM: GPS, GLONASS, Galileo, BeiDou, QZSS, SBAS).
- **Posisi yang dikirim base** (RTCM 1005/1006) vs posisi terdaftar → selisih horizontal &
  vertikal. Peringatan bila horizontal > `position_warn_m` (default 0.5 m): base
  bergeser / koordinat salah.
- Peringatan: tak ada 1005/1006 > 60 s, satelit total < 10, CRC error tinggi.
- Uptime 24 jam (per menit) + riwayat kejadian (connect, disconnect, stalled, resumed,
  posisi bergeser) — disimpan ke `events.jsonl`.
- Rover tersambung: username, base, IP, lama sambung, byte terkirim, jarak ke base.
- Status login Django (terakhir berhasil dihubungi, error terakhir).

UI: `GET /` (HTML), `GET /api/status` (JSON) — **hanya admin** (Basic auth, akun di config; akun Terestria ditolak); `GET /healthz` tanpa login.
Teks UI dalam bahasa Inggris. Dilayani di `127.0.0.1:8080`, dibuka ke luar lewat Caddy (HTTPS).

### Penyimpanan (v1.1)
- **SQLite** `data_dir/caster.db`: kejadian, status per menit per base (uptime 24 j / 7 h / 30 h),
  status terakhir base (last seen + posisi terakhir), sesi rover yang selesai, indeks file mentah.
  Restart (termasuk kill paksa) tidak menghapus riwayat; base yang pernah tersambung tampil
  `offline`, bukan `never`. Menit saat caster mati tidak tercatat dan tidak dihitung di uptime.
- **RTCM mentah per jam per base** `data_dir/raw/<MOUNT>/<YYYY-MM-DD>/<MOUNT>_<YYYYMMDD>_<HH>00.rtcm3`
  (UTC), persis seperti yang dikirim base, untuk post-processing (Emlid Studio / RTKLIB → RINEX).
  Bisa diunduh per hari atau per jam dari halaman status (login admin).
- Retensi: file mentah `raw_retention_days` (default 30), riwayat `history_retention_days` (default 365).
- **Arsip S3** (opsional, `[s3]`): file jam yang sudah selesai diunggah sekali (SigV4, kredensial IAM role
  EC2). Salinan lokal dihapus setelah `local_retention_days` (7) hanya bila sudah terunggah; unduhan data
  lama diambil dari S3. Lifecycle bucket: 90 hari Standard → Glacier IR → hapus 5 tahun.
- Data yang belum di-flush (≤ 5 s) bisa hilang bila proses dibunuh paksa.

### Data base per rentang waktu (v2)
- `GET /rover/bases?from=…&to=…` (login rover) → base, posisi, dan potongan rentang yang datanya ada.
- `GET /rover/raw/<MOUNT>.rtcm3?from=…&to=…` (login rover) → satu aliran RTCM 3 yang sudah
  dipotong dan disambung, dari disk atau S3.
- `GET /raw/<MOUNT>.rtcm3?from=…&to=…` (admin) → sama, untuk halaman status.
- Waktu: ISO UTC `2026-12-11T04:35:00Z` atau detik unix. Batas 24 jam per permintaan.
- Pemotongan memakai waktu epoch di dalam pesan observasi (GPS, GLONASS, Galileo, BeiDou,
  QZSS, SBAS), bukan waktu terima. Posisi base terakhir sebelum rentang ditaruh di depan.
- Jam yang sedang berjalan ikut. Arsip per jam dan unduhan per hari/jam tidak berubah.

### Peta (v1.1)
Peta Leaflet (citra satelit Esri / OpenStreetMap) dengan marker per base berwarna sesuai status,
lingkaran jangkauan 10 km, popup ringkas, tombol "Map" di tiap kartu. Butuh internet di browser
(library & tile dari CDN).

## 3. Non-goals v1
Koreksi jaringan (VRS/MAX), NTRIP over TLS di port 2101, notifikasi, edit base dari UI,
scope per company, konversi RINEX di server.

## 4. Tech
- Rust stable (1.95), satu binary. Crate: `tokio`, `serde`, `serde_json`, `toml`,
  `sha2`, `base64`, `ureq` (HTTPS ke Django), `sqlx` (SQLite). HTTP UI ditulis sendiri (kecil).
- Config TOML (`config.example.toml`). Password admin/base: `salt$sha256hex`,
  dibuat dengan `ntrip-caster hash-password`.

## 5. Commands
```
cargo test
cargo build --release
ntrip-caster run --config /etc/ntrip-caster/config.toml
ntrip-caster check-config --config config.toml
ntrip-caster hash-password            # baca password dari stdin
```

## 6. Struktur
```
src/main.rs      CLI
src/config.rs    config + hash password
src/rtcm.rs      parser frame RTCM3, 1005/1006, MSM, CRC24Q
src/geo.rs       WGS84 geodetic <-> ECEF, ENU
src/ntrip.rs     parsing request NTRIP, Basic auth, chunked, GGA, sourcetable
src/state.rs     status base & rover, event log, uptime
src/db.rs        SQLite (riwayat)
src/recorder.rs  rekam RTCM per jam
src/s3.rs        arsip S3
src/timeutil.rs  tanggal UTC
src/caster.rs    server NTRIP (tokio)
src/web.rs       UI + JSON status
src/login.rs     cek login rover ke Django
src/cut.rs       potong RTCM per rentang waktu
src/ui.html      halaman monitoring
tests/           uji ujung ke ujung (base palsu → caster → rover)
deploy/          systemd, Caddyfile, install.sh, panduan EC2 & Emlid
```

## 7. Boundaries
- Always: test sebelum commit; password tidak pernah ditulis ke log.
- Ask first: langkah di AWS (user menjalankan sendiri), perubahan gis-backend & Terestria.
- Never: menyimpan password user ke disk atau log; memberi akun rover akses ke halaman status; membuka / meng-commit `ntrip.pem` atau kunci lain; menyimpan password plaintext.

## 8. Success criteria
- Emlid push (v1 & v2) diterima; Terestria (RTKLIB v1) menerima data RTCM utuh.
- Rover dengan password salah ditolak 401; password yang diganti/ditolak Django tertolak ≤ 1 jam.
- UI menampilkan status base benar saat base connect, berhenti kirim, dan putus.
- Base yang mengirim posisi 1005 berbeda > 0.5 m dari config ditandai.

- Kode Terestria asli (sourcetable, pemilihan mountpoint, uji akun) lulus terhadap caster ini
  hanya dengan mengganti host.
- Rentang yang melewati pergantian jam keluar sebagai satu aliran tanpa epoch hilang atau ganda.

## 9. Tahap berikut (repo lain)
1. Terestria: unduh data base per rentang waktu (SPEC Terestria modul M2).
