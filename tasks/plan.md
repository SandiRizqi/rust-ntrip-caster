# Plan: pengganti InaCORS tanpa ubah aplikasi (v2)

Permintaan user 2026-12-11. Rincian perilaku ada di SPEC.md.

| Task | Isi | Bergantung |
|---|---|---|
| C1 | Login rover lewat endpoint login Django; sinkron user dihapus | - |
| C2 | `Nearest-rtcm3`, posisi base dikirim lebih dulu, port 2001 | C1 |
| C3 | Data base per rentang waktu (rover dan admin) | C1 |
| C4 | Halaman status diperbaiki | C1, C3 |
| C5 | Uji dengan kode Terestria asli, README, deploy | C1-C4 |

Keputusan teknis:
- Hasil login hanya di memori. Hash password kantor tidak pernah ditulis ke disk.
- Tidak ada crate baru.
- Koneksi rover `Nearest-rtcm3` tidak diputus saat base berganti; posisi base baru dikirim dulu.
