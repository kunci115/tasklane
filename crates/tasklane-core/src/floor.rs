//! Deterministic risk floor from ticket text. A model may raise the level
//! (`Level::with_model_suggestion`) but never go below this floor.
//!
//! These are starting defaults, not final policy: the keyword table is meant to
//! be edited per install. Matching is a case-insensitive substring search, so it
//! errs on the side of raising the level. The table holds English and Indonesian
//! words: a report written in Indonesian ("gaji", "hak akses", "data pribadi")
//! has to raise the level as much as its English twin. A word that is only a
//! piece of a common harmless one ("migrasi" of "imigrasi", "sandi" of
//! "disandingkan") is not in the table by itself.

use crate::Level;

const RULES: &[(&str, Level, &[&str])] = &[
    (
        "database migration",
        Level::L2,
        &[
            "migration",
            "alter table",
            "schema change",
            "migrasi data",
            "migrasi database",
            "migrasi tabel",
            "ubah skema",
            "skema database",
        ],
    ),
    (
        "login or permissions",
        Level::L2,
        &[
            "login",
            "password",
            "permission",
            "authentication",
            "roles",
            "kata sandi",
            "lupa sandi",
            "reset sandi",
            "ganti sandi",
            "ubah sandi",
            "hak akses",
            "izin akses",
            "otorisasi",
            "autentikasi",
            "otentikasi",
        ],
    ),
    (
        "secrets",
        Level::L3,
        &[
            "secret",
            "api key",
            "credential",
            "kunci api",
            "kredensial",
            "token akses",
        ],
    ),
    (
        "deploy or infrastructure",
        Level::L2,
        &[
            "deploy",
            "infrastructure",
            "dockerfile",
            "terraform",
            "infrastruktur",
        ],
    ),
    (
        "payments",
        Level::L3,
        &[
            "payment",
            "invoice",
            "refund",
            "pembayaran",
            "tagihan",
            "faktur",
            "pengembalian dana",
        ],
    ),
    (
        "payroll",
        Level::L2,
        &[
            "payroll",
            "salary",
            "gaji",
            "tunjangan",
            "lembur",
            "pph21",
            "pph 21",
            "bpjs",
        ],
    ),
    (
        "message templates",
        Level::L2,
        &["template", "bot wording", "templat"],
    ),
    (
        "deleting or altering data",
        Level::L3,
        &[
            "delete data",
            "drop table",
            "truncate",
            "purge",
            "hapus data",
            "menghapus data",
            "hapus semua data",
            "kosongkan tabel",
        ],
    ),
    (
        "personal data",
        Level::L3,
        &[
            "personal data",
            "gdpr",
            "passport",
            "data pribadi",
            "paspor",
            "ktp",
            "npwp",
            "rekening",
            "nomor identitas",
            "nomor induk kependudukan",
            "kartu keluarga",
        ],
    ),
    (
        "security or outage",
        Level::L2,
        &[
            "leak",
            "vulnerab",
            "outage",
            "security",
            "kebocoran",
            "kerentanan",
            "keamanan",
            "diretas",
            "peretas",
            "bobol",
            "mati total",
        ],
    ),
];

/// Floor level and the names of the rules that matched.
pub fn floor_from_text(text: &str) -> (Level, Vec<&'static str>) {
    let text = text.to_lowercase();
    let mut level = Level::L1;
    let mut why = Vec::new();
    for (name, lvl, words) in RULES {
        if words.iter().any(|w| text.contains(w)) {
            level = level.max(*lvl);
            why.push(*name);
        }
    }
    (level, why)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_level_one() {
        assert_eq!(
            floor_from_text("Button colour is wrong on the report page"),
            (Level::L1, vec![])
        );
    }

    #[test]
    fn migration_is_level_two() {
        let (l, why) = floor_from_text("Needs a Database MIGRATION for the new column");
        assert_eq!(l, Level::L2);
        assert_eq!(why, vec!["database migration"]);
    }

    #[test]
    fn a_report_in_indonesian_raises_the_level_like_its_english_twin() {
        for (text, level, rule) in [
            (
                "Pengguna lupa sandi dan tidak bisa masuk",
                Level::L2,
                "login or permissions",
            ),
            (
                "Hak akses staf HR salah setelah mutasi",
                Level::L2,
                "login or permissions",
            ),
            ("Slip gaji bulan ini salah hitung", Level::L2, "payroll"),
            (
                "Perhitungan lembur dan tunjangan tidak sesuai",
                Level::L2,
                "payroll",
            ),
            (
                "Penggajian karyawan harian tidak muncul",
                Level::L2,
                "payroll",
            ),
            ("Pembayaran tagihan vendor ganda", Level::L3, "payments"),
            (
                "Data pribadi karyawan tampil di halaman publik",
                Level::L3,
                "personal data",
            ),
            (
                "Nomor KTP dan rekening terlihat oleh semua staf",
                Level::L3,
                "personal data",
            ),
            ("Kunci API disimpan di halaman", Level::L3, "secrets"),
            (
                "Perlu migrasi data lama ke kolom baru",
                Level::L2,
                "database migration",
            ),
            (
                "Ada kebocoran data di export",
                Level::L2,
                "security or outage",
            ),
            (
                "Tolong hapus data karyawan yang keluar",
                Level::L3,
                "deleting or altering data",
            ),
        ] {
            let (l, why) = floor_from_text(text);
            assert_eq!(l, level, "{text}: {why:?}");
            assert!(why.contains(&rule), "{text}: {why:?}");
        }
    }

    #[test]
    fn ordinary_indonesian_words_that_contain_a_piece_of_a_rule_do_not_raise_it() {
        for text in [
            "Tombol simpan berwarna salah di halaman laporan",
            "Izin imigrasi pekerja asing perlu kolom tanggal",
            "Hasil disandingkan dengan bulan lalu, tampilannya kurang rapi",
            "Gajah di logo tampak terpotong",
            "Teks bantuan perlu diperbaiki di menu cuti",
        ] {
            assert_eq!(floor_from_text(text), (Level::L1, vec![]), "{text}");
        }
    }

    #[test]
    fn highest_matching_rule_wins_and_all_reasons_are_listed() {
        let (l, why) = floor_from_text("login broken after payment refund");
        assert_eq!(l, Level::L3);
        assert_eq!(why, vec!["login or permissions", "payments"]);
    }
}
