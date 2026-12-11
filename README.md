# rust-ntrip-caster

Caster NTRIP kecil untuk base RTK kebun, dengan halaman status. Satu binary Rust.

- **Base** (Emlid atau receiver lain) mengirim koreksi RTCM 3 ke caster lewat NTRIP 1 (`SOURCE`) atau NTRIP 2 (`POST`).
- **Rover** (Terestria Phone RTK, Emlid rover, dll.) mengambil koreksi lewat NTRIP 1/2 dengan akun dari Django.
- **Halaman status** (`https://rtk.domain-anda/`): peta base (warna sesuai status, jangkauan 10 km),
  status tiap base, satelit, posisi yang dikirim base vs posisi terdaftar, uptime 24 jam / 7 hari / 30 hari,
  rover yang tersambung, riwayat sesi rover, riwayat gangguan.
- **Penyimpanan**: riwayat di SQLite (`caster.db`), tetap ada setelah restart; aliran RTCM tiap base
  direkam per jam untuk **post-processing** dan bisa diunduh dari halaman status.

Detail keputusan desain ada di [SPEC.md](SPEC.md).

## Pengembangan

```
cargo test                      # unit + uji ujung ke ujung (base palsu → caster → rover)
cargo run -- check-config --config config.toml
cargo run -- run --config config.toml
cargo run --example fake_base -- 127.0.0.1:2101 KBN01 <password-base> -0.5 117.1 45
```

`fake_base` mengirim data RTCM tiruan (posisi 1005 + header MSM). Gunanya hanya untuk
menguji caster dan halaman status, bukan untuk RTK.

## Deploy ke EC2

### 1. Instance

| Item | Nilai |
|---|---|
| Region | Asia Pacific (Jakarta) `ap-southeast-3` |
| Tipe | `t4g.micro` (ARM) atau `t3.micro` — cukup untuk 20 base + puluhan rover |
| OS | Ubuntu Server 24.04 LTS |
| Disk | gp3, ±(jumlah base × 3 GB × hari retensi / 30) + 10 GB. 20 base, 30 hari → **80 GB**; dengan arsip S3 (7 hari di disk) → **30 GB** |
| IP | Pasang **Elastic IP**, supaya alamat tidak berubah saat instance restart |

**Security group (inbound):**

| Port | Sumber | Untuk |
|---|---|---|
| 22/tcp | IP kantor Anda saja | SSH |
| 2101/tcp | 0.0.0.0/0 | NTRIP (base dan rover memakai jaringan seluler, IP-nya berubah-ubah) |
| 80/tcp, 443/tcp | 0.0.0.0/0 | Halaman status lewat Caddy (HTTPS otomatis) |

Port 8080 **jangan** dibuka; halaman status hanya bisa diakses lewat Caddy.

**DNS:** buat record A, misalnya `rtk.domain-anda` → Elastic IP. Base dan Terestria
sebaiknya memakai nama ini, bukan IP, supaya server bisa dipindah tanpa mengubah 20 base.

### 2. Pasang caster

```bash
ssh -i ntrip.pem ubuntu@rtk.domain-anda
sudo apt update && sudo apt install -y build-essential git
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh   # lalu logout/login
git clone <repo-ini> rust-ntrip-caster   # atau salin folder dengan scp
cd rust-ntrip-caster
sudo bash deploy/install.sh
```

`install.sh` membangun binary rilis, membuat user sistem `ntrip`, folder
`/etc/ntrip-caster` dan `/var/lib/ntrip-caster`, lalu memasang service systemd.
Script yang sama dipakai untuk update.

### 3. Isi config

```bash
ntrip-caster hash-password          # ketik password, Enter → salin hasilnya
sudo nano /etc/ntrip-caster/config.toml
sudo nano /etc/ntrip-caster/env     # NTRIP_DJANGO_KEY=<kunci dari backend>
sudo ntrip-caster check-config --config /etc/ntrip-caster/config.toml
sudo systemctl restart ntrip-caster
journalctl -u ntrip-caster -f       # log
```

- Satu blok `[[base]]` per kebun. Setiap base punya **password sendiri**, jadi satu
  base yang bocor tidak membuka base lain.
- `lat`, `lon`, `height` = koordinat base yang sama dengan yang dimasukkan di Emlid.
  `height` adalah **tinggi elipsoid**, bukan tinggi MSL.
- Base baru: tambah blok `[[base]]`, lalu `sudo systemctl restart ntrip-caster`.
  Rover yang sedang tersambung akan putus beberapa detik dan tersambung lagi otomatis.

### 4. HTTPS untuk halaman status

```bash
sudo apt install -y caddy
sudo cp deploy/Caddyfile /etc/caddy/Caddyfile   # ganti rtk.example.com dengan domain Anda
sudo systemctl reload caddy
```

Buka `https://rtk.domain-anda/` dan login dengan user `[admin]`. Login yang 10 kali
salah dalam 5 menit diblokir 5 menit per IP (berlaku juga untuk login NTRIP).

## Data untuk post-processing (PPK)

Caster merekam aliran RTCM tiap base apa adanya, satu file per jam (UTC):

```
/var/lib/ntrip-caster/raw/KBN01/2026-12-09/KBN01_20261209_1300.rtcm3
```

Di halaman status, buka kartu base → **Raw data for post-processing** → klik tanggal untuk
mengunduh satu hari (semua jam digabung). Satu jam: `https://rtk.domain-anda/raw/KBN01/2026-12-09/13.rtcm3`.

Ubah ke RINEX dengan **Emlid Studio** (Convert → RTCM3) atau RTKLIB `convbin`:

```
convbin -r rtcm3 -tr 2026/12/09 00:00:00 KBN01_20261209.rtcm3 -o KBN01.obs -n KBN01.nav
```

`-tr` (perkiraan waktu) wajib untuk RTCM. Base harus mengirim **MSM4 atau MSM7** (berisi fase
carrier); MSM4 1 Hz sudah cukup untuk PPK. Koordinat base untuk PPK = koordinat di config.

Retensi diatur di `[storage]`: file mentah default 30 hari, riwayat default 365 hari.
Untuk arsip lebih lama, pakai S3 (bagian berikut).

## Arsip ke S3

Setelah satu jam selesai, filenya diunggah ke S3 sekali. Salinan di server dihapus setelah
7 hari, **hanya bila sudah ada di S3**. Bila S3 tidak terjangkau, rekaman tetap di disk dan dicoba
lagi tiap menit (halaman status menampilkan peringatan). Data lama tetap bisa diunduh dari halaman status.

Jangan me-mount S3 (s3fs / Mountpoint) sebagai `data_dir`: perekam terus menambah file dan SQLite
butuh locking, keduanya tidak cocok dengan S3.

1. **Buat bucket** (privat, region sama dengan EC2; nama tanpa titik):

   ```
   aws s3api create-bucket --bucket NAMA-BUCKET --region ap-southeast-3 --create-bucket-configuration LocationConstraint=ap-southeast-3
   ```

2. **Lifecycle**: 90 hari Standard → Glacier Instant Retrieval → dihapus setelah 5 tahun:

   ```
   aws s3api put-bucket-lifecycle-configuration --bucket NAMA-BUCKET --region ap-southeast-3 --lifecycle-configuration file://deploy/s3-lifecycle.json
   ```

   Pakai Glacier *Instant Retrieval*; kelas Glacier lain butuh restore berjam-jam sebelum bisa diunduh.

3. **IAM role untuk EC2**: ganti `NAMA-BUCKET` di `deploy/s3-policy.json`, buat role dengan trusted
   entity *EC2* dan policy itu, lalu pasang di instance (EC2 → Actions → Security → Modify IAM role).
   Tidak ada access key yang disimpan di server.

4. Aktifkan `[s3]` di `/etc/ntrip-caster/config.toml`, lalu `sudo systemctl restart ntrip-caster`.
   Dalam beberapa menit halaman status menampilkan "Archive s3://…" dengan waktu upload terakhir.

**Credentials:** dari IAM role (IMDSv2), atau env `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
`AWS_SESSION_TOKEN` bila di luar EC2. **Jangan** simpan keys di config.

**Retensi:** dengan `[s3]`, yang berlaku adalah `local_retention_days` (salinan di server) dan
`retention_days` (arsip); `storage.raw_retention_days` hanya dipakai tanpa S3.

**Backup riwayat:** `sqlite3 /var/lib/ntrip-caster/caster.db ".backup /tmp/caster-backup.db"`,
atau snapshot EBS terjadwal.

## Setelan Emlid sebagai base

Di Emlid Flow, buka **Base mode**:

1. **Base coordinates**: pakai koordinat manual yang sudah ditetapkan (statik + PPP/PPK,
   atau dari InaCORS). Jangan pakai *Average single* untuk base permanen.
2. **Base output → NTRIP**:
   - Address: `rtk.domain-anda`, Port: `2101`
   - Mountpoint: sama dengan `mountpoint` di config (mis. `KBN01`)
   - Password: password base (yang belum di-hash)
   - Username: kosongkan, kecuali Anda mengisi `username` di config
3. **RTCM3 messages** (hemat kuota, cukup untuk Phone RTK):
   - 1006 (posisi base) setiap 10 s
   - MSM4: 1074 GPS, 1084 GLONASS, 1094 Galileo, 1124 BeiDou, setiap 1 Hz
   - 1230 (GLONASS biases) setiap 10 s

Perkiraan pemakaian: ±1–3 GB per bulan per base.

Setelah base tersambung, buka halaman status dan cek **Reported position**. Selisihnya
dengan posisi terdaftar harus mendekati 0. Kalau tidak, koordinat di Emlid dan di config
berbeda, atau tinggi antena salah.

## Akun rover dari Django

Caster tidak menyimpan password LDAP. Kontrak yang harus disediakan gis-backend:

**Untuk Terestria** — `GET /mobile/ntrip/credential/` (Token auth yang sudah ada):

```json
{"host": "rtk.domain-anda", "port": 2101, "username": "andi", "password": "<acak per user>"}
```

**Untuk caster** — `GET /mobile/ntrip/caster-sync/`, header `X-Caster-Key: <kunci>`:

```json
{"users": [{"username": "andi", "password_sha256": "<sha256 hex dari password acak>"}]}
```

- Hanya user aktif yang ikut dalam daftar. User yang dinonaktifkan kehilangan akses ≤ 60 s.
- Caster menyimpan daftar terakhir di `/var/lib/ntrip-caster/users-cache.json`, jadi rover
  tetap bisa tersambung saat Django sedang down.
- Status sinkron (jumlah user, terakhir sukses, error) tampil di bagian atas halaman status.

Untuk uji tanpa Django, hapus blok `[django]` dan pakai `[[rover]]` di config.

## Troubleshooting

### S3 upload tidak berjalan
- Pastikan `s3.bucket`, `s3.region` di config benar
- Pastikan credentials AWS tersedia via env vars atau EC2 instance role
- Cek log dengan `journalctl -u ntrip-caster -f`, cari prefix `[s3]`
- Upload baru jalan setelah jam selesai + 2 menit

### Django sync tidak berhasil
- Pastikan `django.sync_url` bisa diakses dari server
- Pastikan `NTRIP_DJANGO_KEY` env variable diisi dengan benar
- Cek log untuk error: `journalctl -u ntrip-caster -f`
- File `/var/lib/ntrip-caster/users-cache.json` berisi cache user terakhir (rover tetap bisa connect saat Django down)

### Base terus disconnect
- Cek `idle_timeout_secs` (default 60s) - base harus kirim data minimal setiap ini
- Cek `stale_after_secs` (default 10s) - base dianggap stalled jika tidak kirim data

### Raw file tidak direkam
- Pastikan `storage.record_raw = true`
- Cek permission folder `/var/lib/ntrip-caster/raw/`
- Cek log untuk error: `journalctl -u ntrip-caster -f`, cari prefix `[raw]`

## Arti status base

| Status | Arti |
|---|---|
| Online | Tersambung dan mengirim data |
| Online with issues | Tersambung, tetapi ada masalah: posisi bergeser > `position_warn_m`, tidak ada pesan posisi 1005/1006, atau satelit < 10 |
| No data | Tersambung, tetapi tidak ada data > `stale_after_secs` (base hang / sinyal sangat lemah) |
| Offline | Pernah tersambung, sekarang putus (listrik, internet, kuota) |
| Never connected | Belum pernah tersambung sejak caster dijalankan |

Sourcetable hanya berisi base yang sedang mengirim data, sehingga Terestria otomatis
memilih base terdekat yang hidup.
