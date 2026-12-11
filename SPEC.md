# SPEC — rust-ntrip-caster

> Status: v1 (disetujui lewat chat 2026-12-09)
> Lokasi: `D:\Developments\rust-ntrip-caster`

## 1. Objective

Caster NTRIP sendiri di satu EC2 (region Jakarta) untuk ±20 base RTK di kebun
Kalimantan Timur & Tengah, dipakai Phone RTK di Terestria sebagai pengganti /
pelengkap InaCORS.

```
Emlid / base lain ──push NTRIP (v1 SOURCE / v2 POST)──▶ caster :2101 ──GET──▶ Terestria (RTKLIB, NTRIP v1)
                                                         │
                         Django gis-backend ◀── sync user tiap 60 s
                                                         │
                               Admin ──HTTPS (Caddy)──▶ UI status :8080
```

Keputusan user:

| Topik | Keputusan |
|---|---|
| Akses rover | **Semua user yang bisa login Terestria** (user aktif Django) boleh memakai semua base. |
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
- Sourcetable (`GET /` atau mountpoint tak dikenal/offline) **tanpa login**, hanya
  berisi base yang sedang online, dengan koordinat base (Terestria memilih base
  terdekat dari sini). Field `nmea=0`, `solution=0` (single base).
- Rover mengirim GGA → caster mencatat jarak rover ke base (bukan posisinya).
- Pembatasan brute force: IP dengan ≥10 login gagal dalam 5 menit ditolak 5 menit.

### Kredensial rover dari Django
- Password LDAP **tidak** dipakai untuk NTRIP (Basic auth NTRIP tidak terenkripsi).
- Django membuat **password NTRIP acak per user**. Terestria mengambilnya lewat
  `GET /mobile/ntrip/credential/` (Token auth yang sudah ada) → `{host, port, username, password}`.
- Caster menarik `GET /mobile/ntrip/caster-sync/` (header `X-Caster-Key`) tiap 60 s
  → `{"users": [{"username": "...", "password_sha256": "<hex>"}]}` untuk user aktif.
  Salinan terakhir disimpan di disk: **Django down ≠ RTK mati**.
- User dinonaktifkan di Django → akses ke caster hilang ≤ 60 s.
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
- Status sinkron Django (terakhir sukses, error terakhir, jumlah user).

UI: `GET /` (HTML), `GET /api/status` (JSON) — Basic auth admin; `GET /healthz` tanpa login.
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
- Kunci Django dari env `NTRIP_DJANGO_KEY` (bukan di file config).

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
src/sync.rs      sinkron user dari Django
src/ui.html      halaman monitoring
tests/           uji ujung ke ujung (base palsu → caster → rover)
deploy/          systemd, Caddyfile, install.sh, panduan EC2 & Emlid
```

## 7. Boundaries
- Always: test sebelum commit; password tidak pernah ditulis ke log.
- Ask first: langkah di AWS (user menjalankan sendiri), perubahan gis-backend & Terestria.
- Never: membuka / meng-commit `ntrip.pem` atau kunci lain; menyimpan password plaintext.

## 8. Success criteria
- Emlid push (v1 & v2) diterima; Terestria (RTKLIB v1) menerima data RTCM utuh.
- Rover dengan password salah ditolak 401; user Django nonaktif tertolak ≤ 60 s.
- UI menampilkan status base benar saat base connect, berhenti kirim, dan putus.
- Base yang mengirim posisi 1005 berbeda > 0.5 m dari config ditandai.

## 9. Tahap berikut (repo lain)
1. gis-backend: model password NTRIP + 2 endpoint di atas.
2. Terestria: preset caster "Company RTK" yang mengisi host/user/password otomatis.
