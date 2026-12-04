// ccwc: Unix `wc` aracının Rust ile yazılmış bir kopyası.
// Referans: macOS'taki /usr/bin/wc. Davranışı ona birebir uyacak şekilde
// yazıldı ve onunla karşılaştırılarak test edildi.
//
// Kullanım:  ccwc [-Lclmw] [dosya ...]
//   -c  bayt sayısı
//   -l  satır sayısı (\n karakteri sayısı)
//   -w  kelime sayısı (boşluklarla ayrılmış gruplar)
//   -m  karakter sayısı (locale'e göre; UTF-8'de 'ü' = 1 karakter)
//   -L  en uzun satırın uzunluğu (bayt; -m ile karakter)
// Bayrak verilmezse -l -w -c varsayılır. -c ve -m birbirini iptal eder.
// Dosya verilmezse stdin'den okunur. Birden fazla dosyada sonda "total"
// satırı basılır.
//
// macOS wc'den bilinen farklar. İkisi de wc'nin hatası, bilerek kopyalanmadı:
// 1. Tek baytlık locale'de -m ile -l ya da -L verilip -w verilmezse wc'nin
//    total satırında karakter sayısı hep 0 çıkar. ccwc doğru toplamı basar.
// 2. Pipe'tan okurken geçersiz bir bayt dizisi okuma sınırına denk gelirse
//    wc -m bir karakter kaçırabilir. ccwc'nin sonucu bölünmeden bağımsızdır.
//
// Test: `cargo test` ve gerçek wc ile karşılaştırma için
// `python3 scripts/fuzz_vs_wc.py target/release/ccwc 3000 1`

// Rust'ın normal başlangıç kodunu kullanmıyoruz, main'i C gibi kendimiz
// tanımlıyoruz (nedeni aşağıda, "8) BAŞLANGIÇ" bölümünde). Testlerde ise
// Rust'ın test çalıştırıcısı kendi main'ini getirir.
#![cfg_attr(not(test), no_main)]
#![cfg_attr(test, allow(dead_code))]

use std::env;
use std::ffi::{OsStr, OsString, c_int};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;

/// Bir girdi için sayılan değerler. u64: 4 GB'tan büyük dosyalar için de
/// taşma olmasın.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Counts {
    lines: u64,
    words: u64,
    bytes: u64,
    chars: u64,
    /// -L: en uzun satırın uzunluğu.
    longest: u64,
}

impl Counts {
    /// "total" satırı için: sayılar toplanır, en uzun satır için en büyüğü alınır.
    fn add(&mut self, other: &Counts) {
        self.lines += other.lines;
        self.words += other.words;
        self.bytes += other.bytes;
        self.chars += other.chars;
        self.longest = self.longest.max(other.longest);
    }
}

/// Kullanıcının hangi sayıları görmek istediği (komut satırındaki bayraklar).
#[derive(Debug, Default, PartialEq)]
struct Options {
    lines: bool,
    words: bool,
    bytes: bool,
    chars: bool,
    longest: bool,
}

// ---------------------------------------------------------------------------
// 1) LOCALE: Metnin hangi kodlamayla okunacağı.
//
//    Unix'te bu ortam değişkenleriyle seçilir: LC_ALL > LC_CTYPE > LANG.
//    İlk dolu olan kullanılır. Geçersizse diğerine bakılmaz, "C" olur.
//
//    macOS'ta her locale'in /usr/share/locale/<ad>/LC_CTYPE adında bir
//    dosyası vardır. Dosya "RuneMagB" imzasıyla başlar, ardından kodlamanın
//    adı gelir: "UTF-8", "NONE:ISO8859-9" (tek baytlık) gibi. Locale'in adına
//    bakarak tahmin yürütmek yanlış olur: "tr_TR" de UTF-8'dir,
//    "en_US.utf8" (küçük harf) ise macOS'ta geçersizdir. Bu yüzden dosyanın
//    kendisini okuyoruz, macOS'un yaptığı gibi.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Encoding {
    /// UTF-8: bir karakter 1-4 bayt. Kendi (hızlı) çözücümüzle okunur.
    Utf8,
    /// Her bayt bir karakter ("C" locale'i, ISO8859-x vb.).
    /// `nbsp_is_space`: 0xA0 baytı boşluk mu? (Sadece PT154 locale'inde.)
    SingleByte { nbsp_is_space: bool },
    /// Diğer çok baytlı kodlamalar (Shift-JIS, GB18030, Big5, EUC...).
    /// Bunlar sistemin C kütüphanesiyle çözülür (bkz. 3. bölüm).
    Multibyte(String),
}

const C_LOCALE: Encoding = Encoding::SingleByte { nbsp_is_space: false };

fn encoding_from_env() -> Encoding {
    let name = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|var| env::var_os(var))
        .find(|value| !value.is_empty());
    match name {
        Some(name) => encoding_of_locale(&name),
        None => C_LOCALE,
    }
}

#[cfg(target_os = "macos")]
fn encoding_of_locale(name: &OsStr) -> Encoding {
    let bytes = name.as_bytes();
    // "/" içeren adlar güvenlik nedeniyle reddedilir (macOS da reddeder).
    if bytes == b"C" || bytes == b"POSIX" || bytes.contains(&b'/') {
        return C_LOCALE;
    }

    let path = std::path::Path::new("/usr/share/locale")
        .join(name)
        .join("LC_CTYPE");
    let mut header = [0u8; 40];
    let read_ok = File::open(&path)
        .and_then(|mut f| f.read_exact(&mut header))
        .is_ok();
    if !read_ok || &header[..8] != b"RuneMagB" {
        return C_LOCALE; // böyle bir locale yok -> "C"
    }

    // 8. bayttan itibaren en fazla 32 baytlık, \0 ile biten kodlama adı.
    let field = &header[8..40];
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    match &field[..end] {
        b"UTF-8" => Encoding::Utf8,
        b"NONE:PT154" => Encoding::SingleByte { nbsp_is_space: true },
        e if e.starts_with(b"NONE") => C_LOCALE,
        e => Encoding::Multibyte(String::from_utf8_lossy(e).into_owned()),
    }
}

/// macOS dışında (ör. Linux) locale dosyaları farklı yapıdadır. Orada
/// adında "UTF-8" geçiyor mu diye bakmak yeterli bir yaklaşım.
#[cfg(not(target_os = "macos"))]
fn encoding_of_locale(name: &OsStr) -> Encoding {
    let lower = name.to_string_lossy().to_lowercase();
    if lower.contains("utf-8") || lower.contains("utf8") {
        Encoding::Utf8
    } else {
        C_LOCALE
    }
}

// ---------------------------------------------------------------------------
// 2) BOŞLUK TANIMI: Kelimeleri ne ayırır?
// ---------------------------------------------------------------------------

/// Her locale'de geçerli boşluklar: boşluk, \t, \n, dikey tab (0x0B),
/// sayfa sonu (0x0C), \r.
fn is_ascii_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C)
}

/// UTF-8 çözülürken kelime ayırıcılar. Liste, macOS'in C kütüphanesindeki
/// `iswspace` fonksiyonuna Unicode'un tamamı sorularak çıkarıldı
/// (24 karakter). wc de bu fonksiyonu kullanır.
fn is_unicode_space(c: char) -> bool {
    (c.is_ascii() && is_ascii_space(c as u8))
        || matches!(
            c,
            '\u{A0}'                     // NBSP (bölünmez boşluk)
            | '\u{1680}'                 // Ogham boşluğu
            | '\u{2000}'..='\u{200A}'    // çeşitli genişlikte boşluklar
            | '\u{2028}' | '\u{2029}'    // satır / paragraf ayırıcı
            | '\u{202F}' | '\u{205F}'    // dar boşluklar
            | '\u{3000}'                 // tam genişlik (Japonca/Çince) boşluk
        )
}

/// Bayt bayt bakarken (çözmeden) kelime ayırıcılar. macOS wc burada baytı
/// aynı değerli Unicode karakter gibi `iswspace`'e sorar: UTF-8 locale'inde
/// 0xA0 baytı U+00A0 (NBSP) sanılır. Bu yüzden `wc -w`, "aàb" metnini
/// ('à' = C3 A0) 2 kelime sayar.
fn is_space_byte(b: u8, encoding: &Encoding) -> bool {
    let nbsp_is_space = match encoding {
        Encoding::Utf8 => true,
        Encoding::SingleByte { nbsp_is_space } => *nbsp_is_space,
        Encoding::Multibyte(_) => false,
    };
    is_ascii_space(b) || (b == 0xA0 && nbsp_is_space)
}

// ---------------------------------------------------------------------------
// 3) DİĞER ÇOK BAYTLI KODLAMALAR (Shift-JIS, GB18030, Big5, EUC...)
//
//    Yedi farklı kodlamanın çözücüsünü elle yazmak yerine, wc'nin de
//    kullandığı C kütüphanesi fonksiyonlarını doğrudan çağırıyoruz (FFI:
//    Foreign Function Interface). Böylece hangi bayt dizisinin geçerli
//    olduğu ve hangi karakterin boşluk sayıldığı wc ile birebir aynı olur.
//    Örnek: Shift-JIS'teki tam genişlik boşluk (81 40) boşluk sayılır,
//    GB18030'daki (A1 A1) sayılmaz. Bunu ancak sistemin kendi tabloları
//    bilir.
//
//    C fonksiyonlarını çağırmak `unsafe`tir: Rust derleyicisi C kodunun
//    bellek kurallarına uyduğunu kontrol edemez. Bu yüzden unsafe kısmı bu
//    küçük modülde topladık; dışarıya güvenli fonksiyonlar açıyoruz.
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod system_locale {
    use std::ffi::{CStr, c_char, c_int};

    /// C'deki `mbstate_t`: macOS'ta 128 baytlık bir alan.
    #[repr(C, align(8))]
    struct MbState([u8; 128]);

    unsafe extern "C" {
        fn setlocale(category: c_int, locale: *const c_char) -> *mut c_char;
        fn mbrtowc(pwc: *mut i32, s: *const c_char, n: usize, ps: *mut MbState) -> usize;
        safe fn iswspace(wc: i32) -> c_int;
    }

    const LC_CTYPE: c_int = 2; // macOS'taki değeri

    pub enum Decoded {
        /// Geçerli bir karakter: değeri ve kaç bayt tuttuğu.
        Char { wch: i32, len: usize },
        /// Baştaki bayt geçersiz.
        Invalid,
        /// Karakter yarım: devamı henüz gelmedi.
        Incomplete,
    }

    /// C kütüphanesinin karakter ayarını yükler. "" verilirse ortam
    /// değişkenlerinden (wc'nin yaptığı gibi). Başarılıysa true.
    pub fn load(name: &CStr) -> bool {
        // SAFETY: `name` geçerli, \0 ile biten bir C dizgisi. setlocale
        // süreç genelinde bir ayarı değiştirir; ccwc tek iş parçacıklıdır.
        unsafe { !setlocale(LC_CTYPE, name.as_ptr()).is_null() }
    }

    /// `bytes`'ın başındaki karakteri çözer. `bytes` boş olmamalı.
    pub fn decode(bytes: &[u8]) -> Decoded {
        // Her karaktere temiz bir durumla başlıyoruz. Yarım karakterleri
        // C kütüphanesinin durumunda değil, kendi `pending` alanımızda
        // tutuyoruz. Bu sayede sonuç verinin nasıl bölündüğünden bağımsız.
        let mut state = MbState([0; 128]);
        let mut wch: i32 = 0;
        // SAFETY: Tüm işaretçiler geçerli ve yazılabilir; mbrtowc en fazla
        // bytes.len() bayt okur.
        let r = unsafe { mbrtowc(&mut wch, bytes.as_ptr().cast(), bytes.len(), &mut state) };
        match r {
            usize::MAX => Decoded::Invalid,                   // (size_t)-1
            r if r == usize::MAX - 1 => Decoded::Incomplete, // (size_t)-2
            0 => Decoded::Char { wch: 0, len: 1 },           // \0 karakteri
            len => Decoded::Char { wch, len },
        }
    }

    pub fn is_space(wch: i32) -> bool {
        iswspace(wch) != 0
    }

    /// Dosya sonunda yarım kalan baytlar bir hata mı? wc dosya bittiğinde C
    /// kütüphanesine bunu sorar ve hataysa uyarı basar. Cevap kodlamaya göre
    /// değişir: Shift-JIS, GB18030, Big5 "evet" der, EUC kodlamaları "hayır".
    pub fn incomplete_is_error(pending: &[u8]) -> bool {
        let mut state = MbState([0; 128]);
        let mut wch: i32 = 0;
        // SAFETY: İşaretçiler geçerli. İlk çağrı yarım baytları durumun içine
        // alır; ikincisi (NULL, 0) "durum yarım mı kaldı?" diye sorar.
        unsafe {
            mbrtowc(&mut wch, pending.as_ptr().cast(), pending.len(), &mut state);
            mbrtowc(std::ptr::null_mut(), std::ptr::null(), 0, &mut state) == usize::MAX
        }
    }
}

/// macOS dışında bu yola hiç girilmez (encoding_of_locale orada Multibyte
/// döndürmez). Derlenebilsin diye basit bir yedek.
#[cfg(not(target_os = "macos"))]
mod system_locale {
    use std::ffi::CStr;
    pub enum Decoded {
        Char { wch: i32, len: usize },
        Invalid,
        Incomplete,
    }
    pub fn load(_name: &CStr) -> bool {
        false
    }
    pub fn decode(bytes: &[u8]) -> Decoded {
        Decoded::Char { wch: bytes[0] as i32, len: 1 }
    }
    pub fn is_space(wch: i32) -> bool {
        (0..128).contains(&wch) && super::is_ascii_space(wch as u8)
    }
    pub fn incomplete_is_error(_pending: &[u8]) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// 4) SAYMA: Programın kalbi.
//
//    Veri parça parça gelir (feed). Böylece 50 GB'lık bir dosyayı saymak için
//    50 GB bellek gerekmez, 64 KB yeter. Zorluk şu: bir karakter iki
//    parçanın arasına bölünebilir ('ü' = C3 | BC). Bu yüzden parçanın sonunda
//    yarım kalan baytları `pending`'de saklayıp bir sonraki parçanın başına
//    ekliyoruz.
// ---------------------------------------------------------------------------

struct Counter {
    encoding: Encoding,
    /// Baytlar karakterlere çözülsün mü? macOS wc bunu sadece -m
    /// istendiğinde yapar. Sonuçlar birebir tutsun diye biz de öyle yapıyoruz.
    decode: bool,
    /// Kelime sayısı gerekli mi? Gerekmiyorsa (ör. sadece -l) her baytı tek
    /// tek incelemek yerine hızlı yoldan sadece \n'leri sayarız.
    need_words: bool,
    /// En uzun satır (-L) gerekli mi? Gerekiyorsa hızlı yol kullanılamaz.
    need_longest: bool,
    counts: Counts,
    /// Şu an bir kelimenin içinde miyiz? Boşluktan sonra boşluk olmayan bir
    /// şey gelirse yeni kelime başlamıştır.
    in_word: bool,
    /// Şu anki satırın şimdiye kadarki uzunluğu (-L için).
    line_len: u64,
    /// Önceki parçanın sonunda yarım kalan baytlar (en fazla 3).
    pending: Vec<u8>,
    /// Geçersiz bayt dizisi görüldü mü? wc bu durumda bir uyarı basar.
    saw_invalid: bool,
}

impl Counter {
    fn new(encoding: Encoding, decode: bool, need_words: bool, need_longest: bool) -> Self {
        // Tek baytlık kodlamada çözülecek bir şey yok: her bayt bir karakter.
        let decode = decode && matches!(encoding, Encoding::Utf8 | Encoding::Multibyte(_));
        Counter {
            encoding,
            decode,
            need_words,
            need_longest,
            counts: Counts::default(),
            in_word: false,
            line_len: 0,
            pending: Vec::new(),
            saw_invalid: false,
        }
    }

    /// Bir karakteri (ya da baytı) gördük.
    fn see(&mut self, is_space: bool, is_newline: bool) {
        self.counts.chars += 1;
        if is_newline {
            self.counts.lines += 1; // -l: satır = \n sayısı
            // -L: satır bitti. \n ile bitmeyen son satır hiç buraya gelmez,
            // wc de onu saymaz.
            self.counts.longest = self.counts.longest.max(self.line_len);
            self.line_len = 0;
        } else {
            self.line_len += 1;
        }
        if is_space {
            self.in_word = false;
        } else if !self.in_word {
            self.in_word = true;
            self.counts.words += 1; // -w: kelime başlangıcı
        }
    }

    /// Bir sonraki veri parçasını işle.
    fn feed(&mut self, buf: &[u8]) {
        self.counts.bytes += buf.len() as u64; // -c

        if !self.decode && !self.need_words {
            // Hızlı yol: kelime ve karakter çözümü gerekmiyor, sadece \n'ler
            // önemli. Çözme yokken her bayt bir karakterdir.
            self.counts.chars += buf.len() as u64;
            if !self.need_longest {
                // Sadece \n say. Bu basit döngüyü derleyici SIMD komutlarıyla
                // aynı anda 16-32 bayta bakacak şekilde derler.
                self.counts.lines += buf.iter().filter(|&&b| b == b'\n').count() as u64;
            } else {
                // -L: bir sonraki \n'yi bul, aradaki mesafe satırın uzunluğu.
                let mut rest = buf;
                while let Some(i) = rest.iter().position(|&b| b == b'\n') {
                    let len = self.line_len + i as u64;
                    self.counts.longest = self.counts.longest.max(len);
                    self.counts.lines += 1;
                    self.line_len = 0;
                    rest = &rest[i + 1..];
                }
                self.line_len += rest.len() as u64; // satır bir sonraki parçada sürüyor
            }
            return;
        }

        if !self.decode {
            for &b in buf {
                let space = is_space_byte(b, &self.encoding);
                self.see(space, b == b'\n');
            }
            return;
        }

        // Önceki parçadan kalan yarım karakter varsa bu parçanın başına ekle.
        let joined;
        let data: &[u8] = if self.pending.is_empty() {
            buf
        } else {
            let mut j = std::mem::take(&mut self.pending);
            j.extend_from_slice(buf);
            joined = j;
            &joined
        };
        if self.encoding == Encoding::Utf8 {
            self.decode_utf8(data);
        } else {
            self.decode_with_system(data);
        }
    }

    /// UTF-8 çözümü. utf8_chunks() veriyi "geçerli metin" ve "geçersiz
    /// baytlar" parçalarına ayırır.
    fn decode_utf8(&mut self, data: &[u8]) {
        let mut chunks = data.utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            for ch in chunk.valid().chars() {
                self.see(is_unicode_space(ch), ch == '\n');
            }

            let invalid = chunk.invalid();
            // En sonda yarım kalmış bir karakter varsa devamı bir sonraki
            // parçada gelebilir: sakla. Gelmezse finish() onu atar.
            if chunks.peek().is_none() && is_utf8_prefix(invalid) {
                self.pending.extend_from_slice(invalid);
                continue;
            }
            // Geçersiz her bayt bir karakter sayılır. wc baytı aynı değerli
            // Unicode karakter gibi yorumlar: 0xA0 baytı U+00A0 (NBSP) olur
            // ve ayırıcı sayılır.
            for &b in invalid {
                self.saw_invalid = true;
                self.see(is_unicode_space(b as char), false);
            }
        }
    }

    /// Diğer çok baytlı kodlamalar: C kütüphanesiyle karakter karakter çöz.
    fn decode_with_system(&mut self, data: &[u8]) {
        use system_locale::Decoded;
        let mut pos = 0;
        while pos < data.len() {
            match system_locale::decode(&data[pos..]) {
                Decoded::Char { wch, len } => {
                    self.see(system_locale::is_space(wch), wch == i32::from(b'\n'));
                    pos += len;
                }
                Decoded::Invalid => {
                    // wc gibi: geçersiz bayt kendi değeriyle tek bir karakter
                    // sayılır.
                    let b = data[pos];
                    self.saw_invalid = true;
                    self.see(system_locale::is_space(i32::from(b)), b == b'\n');
                    pos += 1;
                }
                Decoded::Incomplete => {
                    self.pending.extend_from_slice(&data[pos..]);
                    break;
                }
            }
        }
    }

    /// Veri bitti. Dosyanın sonunda yarım kalmış bir karakter varsa (ör.
    /// 'ü'nün sadece ilk baytı) wc onu hiç saymaz; biz de atıyoruz.
    /// İkinci değer: uyarı basılmalı mı (geçersiz bayt dizisi görüldü mü)?
    fn finish(self) -> (Counts, bool) {
        let incomplete_at_end = !self.pending.is_empty()
            && match self.encoding {
                Encoding::Utf8 => true, // UTF-8'de yarım karakter her zaman hata
                _ => system_locale::incomplete_is_error(&self.pending),
            };
        (self.counts, self.saw_invalid || incomplete_at_end)
    }
}

/// Bir girdinin sonucu: sayılar ve geçersiz bayt görülüp görülmediği.
type Tally = (Counts, bool);

/// Bu baytlar geçerli bir UTF-8 karakterin yarım kalmış başı mı?
/// İlk bayt kaç baytlık bir karakter olduğunu söyler:
///   110xxxxx -> 2 bayt, 1110xxxx -> 3 bayt, 11110xxx -> 4 bayt.
/// (Devam baytlarının geçerliliğini utf8_chunks() zaten kontrol etti.)
fn is_utf8_prefix(bytes: &[u8]) -> bool {
    let Some(&first) = bytes.first() else {
        return false;
    };
    let needed = match first {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return false,
    };
    bytes.len() < needed
}

/// Bir okuyucudan (dosya ya da stdin) 64 KB'lık parçalar halinde okuyup sayar.
fn count_reader(mut reader: impl Read, encoding: &Encoding, opts: &Options) -> io::Result<Tally> {
    let mut counter = Counter::new(encoding.clone(), opts.chars, opts.words, opts.longest);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break, // dosya sonu
            Ok(n) => counter.feed(&buf[..n]),
            // Okuma bir sinyal yüzünden yarıda kesildiyse tekrar dene.
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(counter.finish())
}

// ---------------------------------------------------------------------------
// 5) ARGÜMANLARI OKUMA: Unix'in standart `getopt` kurallarıyla.
//
//    - "-lw" gibi birleşik bayraklar harf harf işlenir.
//    - İlk bayrak olmayan argümanda bayraklar biter: `ccwc a.txt -l`
//      komutunda "-l" bir DOSYA adıdır.
//    - "--" bayrakların bittiğini söyler: `ccwc -- -l` "-l" adlı dosyayı sayar.
//    - Tek başına "-" de bir dosya adıdır (macOS wc onu stdin saymaz).
//
//    Argümanlar OsString: Unix'te dosya adları UTF-8 olmak zorunda değildir.
//    String kullansaydık geçersiz UTF-8 bir argümanda program çökerdi.
// ---------------------------------------------------------------------------

/// Hata durumunda tanınmayan bayrağın baytını döndürür.
fn parse_args(args: &[OsString]) -> Result<(Options, Vec<OsString>), u8> {
    let mut opts = Options::default();
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_bytes();
        if arg == b"--" {
            i += 1;
            break;
        }
        if arg.len() < 2 || arg[0] != b'-' {
            break; // ilk dosya adı: bayraklar bitti
        }
        for &flag in &arg[1..] {
            match flag {
                b'l' => opts.lines = true,
                b'w' => opts.words = true,
                b'L' => opts.longest = true,
                // -c ve -m birbirini iptal eder, sonra yazılan geçerli olur
                // (macOS `man wc`). Örn: "-cm" -> sadece karakter.
                b'c' => {
                    opts.bytes = true;
                    opts.chars = false;
                }
                b'm' => {
                    opts.chars = true;
                    opts.bytes = false;
                }
                other => return Err(other),
            }
        }
        i += 1;
    }

    // Hiç bayrak verilmediyse -l -w -c varsay.
    if opts == Options::default() {
        opts.lines = true;
        opts.words = true;
        opts.bytes = true;
    }

    Ok((opts, args[i..].to_vec()))
}

// ---------------------------------------------------------------------------
// 6) ÇIKTI: macOS wc gibi her sayının önünde bir boşluk, sonra 7 karakter
//    genişliğinde sağa yaslı sayı. Sayı 7 haneden uzunsa genişler ama
//    öndeki boşluk sayesinde sayılar asla birbirine yapışmaz.
//    Sıra her zaman: satır, kelime, karakter, bayt, en uzun satır.
// ---------------------------------------------------------------------------

fn format_line(c: &Counts, opts: &Options, name: Option<&OsStr>) -> Vec<u8> {
    let mut text = String::new();
    let fields = [
        (opts.lines, c.lines),
        (opts.words, c.words),
        (opts.chars, c.chars),
        (opts.bytes, c.bytes),
        (opts.longest, c.longest),
    ];
    for (enabled, value) in fields {
        if enabled {
            text.push_str(&format!(" {value:>7}"));
        }
    }
    let mut out = text.into_bytes();
    if let Some(name) = name {
        out.push(b' ');
        out.extend_from_slice(name.as_bytes()); // dosya adının ham baytları
    }
    out.push(b'\n');
    out
}

// ---------------------------------------------------------------------------
// 7) HATALAR: stderr'e "ccwc: <dosya>: <aşama>: <mesaj>" biçiminde.
//    Aşama "open" (açılamadı) ya da "read" (okunamadı) olur, wc gibi.
// ---------------------------------------------------------------------------

/// io::Error mesajının sonundaki " (os error 2)" kısmını atar.
fn error_message(e: &io::Error) -> String {
    let text = e.to_string();
    match e.raw_os_error() {
        Some(code) => text
            .strip_suffix(&format!(" (os error {code})"))
            .unwrap_or(&text)
            .to_string(),
        None => text,
    }
}

fn report_error(name: &OsStr, stage: &str, e: &io::Error) {
    warn(name, &format!("{stage}: {}", error_message(e)));
}

/// stderr'e "ccwc: <ad>: <mesaj>" yazar. Dosya adı ham bayt olarak yazılır.
fn warn(name: &OsStr, message: &str) {
    let mut msg = b"ccwc: ".to_vec();
    msg.extend_from_slice(name.as_bytes());
    msg.extend_from_slice(format!(": {message}\n").as_bytes());
    let _ = io::stderr().write_all(&msg); // stderr'e yazılamıyorsa yapacak bir şey yok
}

/// Sayıları basar. Geçersiz bayt dizisi görüldüyse önce wc gibi bir uyarı
/// verir (bu bir hata sayılmaz, çıkış kodu 0 kalır).
fn report_counts(out: &mut Output, tally: &Tally, opts: &Options, name: Option<&OsStr>) {
    let (counts, saw_invalid) = tally;
    if *saw_invalid {
        warn(name.unwrap_or(OsStr::new("stdin")), "Illegal byte sequence");
    }
    out.write_line(&format_line(counts, opts, name));
}

/// Dosyayı okumadan sadece boyutuna bakmak yeter mi? Satır, kelime, en uzun
/// satır ya da çözülmesi gereken karakterler isteniyorsa hayır. Kalan tek
/// istek bayt sayısıdır (tek baytlık locale'de -m de bayt sayısıdır).
fn size_is_enough(encoding: &Encoding, opts: &Options) -> bool {
    let decode = opts.chars && matches!(encoding, Encoding::Utf8 | Encoding::Multibyte(_));
    !opts.lines && !opts.words && !opts.longest && !decode
}

/// Açık bir dosyayı (ya da stdin'i) sayar. Hata olursa hangi aşamada
/// olduğunu da döndürür: "fstat" ya da "read", wc gibi.
fn count_open(file: File, encoding: &Encoding, opts: &Options) -> Result<Tally, (&'static str, io::Error)> {
    // Sadece bayt sayısı gerekiyorsa ve bu normal bir dosyaysa, dosyayı hiç
    // okumadan boyutunu işletim sistemine soruyoruz (wc de böyle yapar,
    // `wc -c < dosya` için de). 1 GB'lık dosyada 0,2 saniye yerine anında.
    // Boyutu 0 görünen dosyalar okunur: bazı sanal dosyalar boyut bildirmez.
    if size_is_enough(encoding, opts) {
        let meta = file.metadata().map_err(|e| ("fstat", e))?;
        if meta.is_file() && meta.len() > 0 {
            let counts = Counts { bytes: meta.len(), chars: meta.len(), ..Default::default() };
            return Ok((counts, false));
        }
    }
    count_reader(file, encoding, opts).map_err(|e| ("read", e))
}

fn count_file(path: &OsStr, encoding: &Encoding, opts: &Options) -> Result<Tally, (&'static str, io::Error)> {
    let file = File::open(path).map_err(|e| ("open", e))?;
    count_open(file, encoding, opts)
}

// ---------------------------------------------------------------------------
// 8) BAŞLANGIÇ: Neden main'i kendimiz tanımlıyoruz?
//
//    Rust programları normalde main'den önce küçük bir başlangıç kodu
//    çalıştırır. Bu kod iki şey yapar:
//      a) Kapalı olan stdin/stdout/stderr'i /dev/null'a bağlar. Böylece
//         `ccwc <&-` (kapalı stdin) boş bir girdi gibi görünür ve hata
//         veremeyiz. wc ise "Bad file descriptor" der.
//      b) SIGPIPE sinyalini yok sayar. C programları (wc dahil) okuyan
//         taraf kapandığında bu sinyalle sessizce sonlanır.
//    `#![no_main]` ile bu başlangıç kodunu atlayıp main'i C programı gibi
//    tanımlıyoruz. Artık ikisinde de wc ile aynı davranıyoruz.
//
//    (a)'nın bir güvenlik nedeni var: stdout kapalıyken açtığımız ilk dosya
//    1 numaralı tanımlayıcıyı alır ve yanlışlıkla o dosyaya yazılabilir.
//    Bunu önlemek için programın EN BAŞINDA, hiçbir dosya açmadan, stdin ve
//    stdout'un kopyasını (dup) alıyoruz ve sonra io::stdout()'u hiç
//    kullanmıyoruz. Tanımlayıcı kapalıysa kopyalama hata verir; hatayı
//    saklayıp wc gibi raporluyoruz.
// ---------------------------------------------------------------------------

/// stdin/stdout'un kopyasını alır. Tanımlayıcı kapalıysa hata döner.
fn duplicate(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<File> {
    fd.try_clone_to_owned().map(File::from)
}

struct Output {
    /// stdout'un kopyası ya da (kapalıysa) kopyalarken alınan hata.
    stdout: io::Result<File>,
    /// Yazarken oluşan ilk hata. wc gibi program sonunda raporlanır.
    error: Option<io::Error>,
}

impl Output {
    fn new(stdout: io::Result<File>) -> Self {
        Output { stdout, error: None }
    }

    /// Bir satır yazar. Okuyan taraf kapanmışsa (ör. `ccwc * | head -1`)
    /// program SIGPIPE sinyaliyle sessizce sonlanır, wc gibi. SIGPIPE
    /// yok sayılıyorsa yazma "Broken pipe" hatası verir; onu da sonda
    /// raporlarız (wc de öyle yapar).
    ///
    /// stdout kapalıysa hata ancak bir şey yazılmaya çalışıldığında oluşur.
    /// Hiç yazılmazsa (ör. tek dosya ve o da yok) wc hata vermez, biz de.
    fn write_line(&mut self, line: &[u8]) {
        if self.error.is_some() {
            return;
        }
        let result = match &mut self.stdout {
            Ok(file) => file.write_all(line),
            Err(e) => Err(io::Error::from_raw_os_error(e.raw_os_error().unwrap_or(0))),
        };
        if let Err(e) = result {
            self.error = Some(e);
        }
    }

    /// Program biterken: yazarken hata olduysa onu döndürür.
    fn finish(self) -> Option<io::Error> {
        self.error
    }
}

/// C'nin göreceği `main` fonksiyonu. Programın çıkış kodunu döndürür.
#[cfg(not(test))]
#[unsafe(no_mangle)]
pub extern "C" fn main(_argc: c_int, _argv: *const *const std::ffi::c_char) -> c_int {
    run()
}

// ---------------------------------------------------------------------------
// run: Parçaları birleştirir. Bir dosyada hata olursa diğerlerine devam
// eder ama sonunda 1 çıkış koduyla biter.
// ---------------------------------------------------------------------------

fn run() -> c_int {
    // İlk iş: hiçbir dosya açmadan stdin ve stdout'u kopyala (8. bölüm).
    let stdin = duplicate(io::stdin().as_fd());
    let mut out = Output::new(duplicate(io::stdout().as_fd()));

    let mut all_args = env::args_os();
    // 0. eleman programın çağrıldığı ad, ör. "./target/release/ccwc".
    let argv0 = all_args.next().unwrap_or_else(|| OsString::from("ccwc"));
    let args: Vec<OsString> = all_args.collect();

    let (opts, files) = match parse_args(&args) {
        Ok(v) => v,
        Err(flag) => {
            // Unix'in getopt'u bu mesajda programın çağrıldığı adı kullanır.
            let mut msg = argv0.as_bytes().to_vec();
            msg.extend_from_slice(b": illegal option -- ");
            msg.push(flag);
            msg.extend_from_slice(b"\nusage: ccwc [-Lclmw] [file ...]\n");
            let _ = io::stderr().write_all(&msg);
            return 1;
        }
    };

    let mut encoding = encoding_from_env();
    if let Encoding::Multibyte(_) = encoding {
        // C kütüphanesinin çözücüsünü locale'e göre ayarla. Olmazsa "C".
        if !system_locale::load(c"") {
            encoding = C_LOCALE;
        }
    }

    let mut ok = true;

    if files.is_empty() {
        // stdin kapalıysa hata, wc'nin ilk dokunduğu aşamada oluşur:
        // boyuta bakacaksa "fstat", okuyacaksa "read".
        let closed_stage = if size_is_enough(&encoding, &opts) { "fstat" } else { "read" };
        let result = match stdin {
            Ok(file) => count_open(file, &encoding, &opts),
            Err(e) => Err((closed_stage, e)),
        };
        match result {
            Ok(tally) => report_counts(&mut out, &tally, &opts, None),
            Err((stage, e)) => {
                report_error(OsStr::new("stdin"), stage, &e);
                ok = false;
            }
        }
    } else {
        let mut total = Counts::default();
        for file in &files {
            match count_file(file, &encoding, &opts) {
                Ok(tally) => {
                    report_counts(&mut out, &tally, &opts, Some(file));
                    total.add(&tally.0);
                }
                Err((stage, e)) => {
                    report_error(file, stage, &e);
                    ok = false;
                }
            }
        }
        if files.len() > 1 {
            out.write_line(&format_line(&total, &opts, Some(OsStr::new("total"))));
        }
    }

    if let Some(e) = out.finish() {
        warn(OsStr::new("stdout"), &error_message(&e));
        ok = false;
    }
    if ok { 0 } else { 1 }
}

// ---------------------------------------------------------------------------
// TESTLER: `cargo test` ile çalışır.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const UTF8: Encoding = Encoding::Utf8;
    const C: Encoding = C_LOCALE;

    /// Veriyi tek seferde say. decode = "-m verildi mi?"
    fn count(data: &[u8], encoding: Encoding, decode: bool) -> Counts {
        tally(data, encoding, decode).0
    }

    fn tally(data: &[u8], encoding: Encoding, decode: bool) -> Tally {
        let mut c = Counter::new(encoding, decode, true, true);
        c.feed(data);
        c.finish()
    }

    /// Veriyi verilen boyutlarda parçalara bölerek say.
    fn count_in_pieces(data: &[u8], encoding: Encoding, decode: bool, sizes: &[usize]) -> Tally {
        let mut c = Counter::new(encoding, decode, true, true);
        let (mut pos, mut k) = (0, 0);
        while pos < data.len() {
            let n = sizes[k % sizes.len()].max(1).min(data.len() - pos);
            c.feed(&data[pos..pos + n]);
            pos += n;
            k += 1;
        }
        c.finish()
    }

    /// Basit, tekrarlanabilir sözde rastgele sayı üreteci (xorshift).
    fn rng(mut seed: u64) -> impl FnMut() -> u64 {
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        }
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    // --- Isınma turundaki örnekler ---

    #[test]
    fn bos_girdi() {
        assert_eq!(count(b"", UTF8, true), Counts::default());
    }

    #[test]
    fn echo_merhaba_dunya() {
        // echo "merhaba dünya" | wc   ->  1  2  15   (wc -m -> 14)
        let c = count("merhaba dünya\n".as_bytes(), UTF8, true);
        assert_eq!((c.lines, c.words, c.bytes, c.chars), (1, 2, 15, 14));
    }

    #[test]
    fn c_localeinde_karakter_bayt_ile_ayni() {
        assert_eq!(count("merhaba dünya\n".as_bytes(), C, true).chars, 15);
    }

    #[test]
    fn sonu_newline_olmayan_satir_sayilmaz() {
        // printf "a\nb\nc" | wc -l  ->  2
        assert_eq!(count(b"a\nb\nc", UTF8, false).lines, 2);
    }

    #[test]
    fn coklu_bosluklar_tek_ayirici_sayilir() {
        assert_eq!(count(b"  bir \t\t iki\r\n\nuc  \x0b\x0c", UTF8, false).words, 3);
    }

    // --- Boşluk tanımı ---

    #[test]
    fn nbsp_utf8de_ayirici_c_localeinde_degil() {
        let data = "a\u{A0}b".as_bytes();
        assert_eq!(count(data, UTF8, true).words, 2);
        assert_eq!(count(data, C, true).words, 1);
    }

    #[test]
    fn pt154_localeinde_a0_ayirici() {
        let pt154 = Encoding::SingleByte { nbsp_is_space: true };
        assert_eq!(count(b"a\xa0b", pt154, true).words, 2);
    }

    #[test]
    fn tam_genislik_bosluk_sadece_m_ile_taninir() {
        // U+3000 = E3 80 80: bayt bayt bakınca boşluk görünmez
        let data = "a\u{3000}b".as_bytes();
        assert_eq!(count(data, UTF8, false).words, 1);
        assert_eq!(count(data, UTF8, true).words, 2);
    }

    #[test]
    fn macos_tuhafligi_a_grave() {
        // 'à' = C3 A0. -m yokken A0 baytı NBSP sanılır -> "aàb" 2 kelime!
        let data = "aàb".as_bytes();
        assert_eq!(count(data, UTF8, false).words, 2);
        assert_eq!(count(data, UTF8, true).words, 1);
    }

    #[test]
    fn iswspace_listesindeki_24_karakter() {
        let spaces = [
            0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x20, 0xA0, 0x1680, 0x2000, 0x2001, 0x2002, 0x2003,
            0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200A, 0x2028, 0x2029, 0x202F,
            0x205F, 0x3000,
        ];
        for cp in 0..=0x10FFFFu32 {
            if let Some(ch) = char::from_u32(cp) {
                assert_eq!(is_unicode_space(ch), spaces.contains(&cp), "U+{cp:04X}");
            }
        }
    }

    // --- Geçersiz UTF-8 ---

    #[test]
    fn gecersiz_baytlar() {
        // Ortadaki geçersiz baytlar birer karakter: E2 82 + 'a' = 3
        assert_eq!(count(b"\xe2\x82a", UTF8, true).chars, 3);
        // Sondaki yarım karakter sayılmaz: 'a' 'b' = 2
        assert_eq!(count(b"ab\xe2\x82", UTF8, true).chars, 2);
        // 0xFF hiçbir zaman geçerli değil, sonda da olsa sayılır
        assert_eq!(count(b"\xff\xfe a", UTF8, true).chars, 4);
        // Sondaki yarım karakter -m ile tamamen yok sayılır: 0 kelime.
        // -m yokken bayt bayt bakılır, baytlar bir kelime oluşturur.
        let c = count(b"\xf0\x9f\x98", UTF8, true);
        assert_eq!((c.chars, c.words), (0, 0));
        assert_eq!(count(b"\xf0\x9f\x98", UTF8, false).words, 1);
        // Geçersiz 0xA0 baytı NBSP gibi ayırıcı sayılır: 2 kelime
        assert_eq!(count(b"a\xa0b", UTF8, true).words, 2);
        // Aşırı uzun kodlama (C0 80) ve vekil karakter (ED A0 80) geçersizdir
        assert_eq!(count(b"\xc0\x80", UTF8, true).chars, 2);
        assert_eq!(count(b"\xed\xa0\x80", UTF8, true).chars, 3);
    }

    #[test]
    fn gecersiz_utf8_uyarisi() {
        assert!(!tally("ü".as_bytes(), UTF8, true).1);
        assert!(tally(b"a\xffb", UTF8, true).1); // ortada geçersiz bayt
        assert!(tally(b"ab\xc3", UTF8, true).1); // sonda yarım karakter
        assert!(!tally(b"a\xffb", UTF8, false).1); // -m yok: çözülmüyor
        assert!(!tally(b"a\xffb", C, true).1); // C locale: çözülmüyor
    }

    // --- -L: en uzun satır ---

    #[test]
    fn en_uzun_satir() {
        // "çok uzun satır" = 14 karakter, 16 bayt
        let data = "kisa\nçok uzun satır\nab".as_bytes();
        assert_eq!(count(data, UTF8, false).longest, 16); // -m yok: bayt
        assert_eq!(count(data, UTF8, true).longest, 14); // -m var: karakter
    }

    #[test]
    fn en_uzun_satir_sonu_newlinesiz_satiri_saymaz() {
        // wc: \n ile bitmeyen son satır hesaba katılmaz
        assert_eq!(count(b"son satir newlinesiz", UTF8, false).longest, 0);
        assert_eq!(count(b"ab\nuzun ama bitmemis", UTF8, false).longest, 2);
    }

    #[test]
    fn en_uzun_satirda_her_bayt_bir_birim() {
        // \t, \r, \0 ve geçersiz baytlar da 1 sayılır
        assert_eq!(count(b"a\tb\r\n", UTF8, false).longest, 4);
        assert_eq!(count(b"a\0b\n", UTF8, false).longest, 3);
        assert_eq!(count("üüü\u{0}\n".as_bytes(), UTF8, true).longest, 4);
        assert_eq!(count(b"\xc3\xbc\xff\xffx\n", UTF8, true).longest, 4);
    }

    #[test]
    fn total_en_uzun_satirin_en_buyugunu_alir() {
        let mut total = Counts::default();
        total.add(&Counts { longest: 16, lines: 2, ..Default::default() });
        total.add(&Counts { longest: 1, lines: 2, ..Default::default() });
        assert_eq!((total.longest, total.lines), (16, 4));
    }

    // --- Parça parça okuma: sonuç bölme şeklinden bağımsız olmalı ---

    #[test]
    fn parcalara_bolunen_karakter() {
        // 'ü' = C3 BC iki ayrı parçada gelse de 1 karakter sayılmalı
        let (c, invalid) = count_in_pieces("ü".as_bytes(), UTF8, true, &[1]);
        assert_eq!((c.chars, c.bytes, invalid), (1, 2, false));
        // 4 baytlık emoji, her bayt ayrı parçada
        let (c, invalid) = count_in_pieces("a😀b".as_bytes(), UTF8, true, &[1]);
        assert_eq!((c.chars, c.words, invalid), (3, 1, false));
    }

    /// Rastgele veriyi rastgele boyutlarda parçalara bölüp, sonucun tek
    /// seferde saymakla aynı olduğunu kontrol eder.
    #[test]
    fn rastgele_parcalama_ayni_sonucu_verir() {
        let mut rand = rng(0x2545_F491_4F6C_DD1D);
        // UTF-8'in zor kısımlarını sık üreten bir bayt havuzu
        let pool: &[u8] = b" \n\t\xa0\x80\xbf\xc2\xc3\xbc\xe2\x82\xac\xe3\x80\xf0\x9f\x98\xed\xf4\x90\xffab";
        for _ in 0..3000 {
            let len = (rand() % 40) as usize;
            let data: Vec<u8> = (0..len).map(|_| pool[(rand() % pool.len() as u64) as usize]).collect();
            let sizes: Vec<usize> = (0..4).map(|_| (rand() % 5 + 1) as usize).collect();
            for (enc, decode) in [(UTF8, true), (UTF8, false), (C, true)] {
                assert_eq!(
                    tally(&data, enc.clone(), decode),
                    count_in_pieces(&data, enc.clone(), decode, &sizes),
                    "veri={data:02x?} parcalar={sizes:?}"
                );
                // Hızlı yollar (kelime gerekmiyor; -L var ya da yok) parçalara
                // bölünse bile aynı satır/bayt/karakter/en uzun satır
                // sayısını vermeli (çözme yokken).
                if !decode || enc != UTF8 {
                    let (s, _) = tally(&data, enc.clone(), decode);
                    let mut fast = Counter::new(enc.clone(), decode, false, false);
                    fast.feed(&data);
                    let (f, _) = fast.finish();
                    assert_eq!((f.lines, f.bytes, f.chars), (s.lines, s.bytes, s.chars));
                    let mut fast_l = Counter::new(enc.clone(), decode, false, true);
                    let mut pos = 0;
                    for &n in sizes.iter().cycle() {
                        if pos >= data.len() {
                            break;
                        }
                        let end = (pos + n).min(data.len());
                        fast_l.feed(&data[pos..end]);
                        pos = end;
                    }
                    let (f, _) = fast_l.finish();
                    assert_eq!(
                        (f.lines, f.bytes, f.chars, f.longest),
                        (s.lines, s.bytes, s.chars, s.longest),
                        "veri={data:02x?} parcalar={sizes:?}"
                    );
                }
            }
        }
    }

    // --- Diğer çok baytlı kodlamalar (C kütüphanesiyle) ---
    // setlocale süreç genelinde bir ayar olduğu için hepsi tek testte,
    // sırayla çalışır.

    #[cfg(target_os = "macos")]
    #[test]
    fn dogu_asya_kodlamalari() {
        let mb = |name: &str| Encoding::Multibyte(name.to_string());

        // Dosya sonundaki yarım karakter: SJIS'te uyarı var, EUC'de yok
        assert!(system_locale::load(c"ja_JP.eucJP"));
        let (c, warn) = tally(b"ab\xa1", mb("EUC-JP"), true);
        assert_eq!((c.chars, warn), (2, false));
        // EUC ikinci baytı denetlemez: "ff b" tek karakterdir
        assert_eq!(count(b"a\xffb", mb("EUC-JP"), true).chars, 2);

        assert!(system_locale::load(c"ja_JP.SJIS"));
        // "a", tam genişlik boşluk (81 40), "b", Japonca あ (82 A0), "c", \n
        let sjis = b"a\x81\x40b\x82\xa0c\n";
        let c = count(sjis, mb("MSKanji"), true);
        assert_eq!((c.chars, c.words, c.lines, c.longest), (6, 2, 1, 5));
        // -m yokken bayt bayt: 81 40 boşluk sayılmaz -> tek kelime
        assert_eq!(count(sjis, mb("MSKanji"), false).words, 1);
        // Yarım karakter (81) sonda: sayılmaz, uyarı verir
        let (c, invalid) = tally(b"ab\x81", mb("MSKanji"), true);
        assert_eq!((c.chars, invalid), (2, true));
        // 81 7F geçersiz: 81 tek başına bir karakter, 7F de bir karakter
        let (c, invalid) = tally(b"\x81\x7f", mb("MSKanji"), true);
        assert_eq!((c.chars, invalid), (2, true));

        assert!(system_locale::load(c"zh_CN.GB18030"));
        // 4 baytlık GB18030 karakteri (81 30 81 30) 1 karakterdir;
        // A1 A1 (tam genişlik boşluk) bu locale'de boşluk SAYILMAZ.
        let c = count(b"\x81\x30\x81\x30\xa1\xa1x", mb("GB18030"), true);
        assert_eq!((c.chars, c.words), (3, 1));

        assert!(system_locale::load(c"ja_JP.eucJP"));
        // EUC-JP'de A1 A1 boşluktur; 8F A1 A1 üç baytlık tek karakterdir
        let c = count(b"a\xa1\xa1b\x8f\xa1\xa1", mb("EUC-JP"), true);
        assert_eq!((c.chars, c.words), (4, 2));

        // Parçalara bölmek sonucu değiştirmemeli
        let mut rand = rng(42);
        let pool: &[u8] = b" \n\x81\x40\x82\xa0\x7f\xa1\x8e\x8f\xff\x80a";
        for (locale, enc) in [(c"ja_JP.SJIS", "MSKanji"), (c"ja_JP.eucJP", "EUC-JP"), (c"zh_CN.GB18030", "GB18030"), (c"zh_TW.Big5", "BIG5")] {
            assert!(system_locale::load(locale));
            for _ in 0..500 {
                let len = (rand() % 30) as usize;
                let data: Vec<u8> = (0..len).map(|_| pool[(rand() % pool.len() as u64) as usize]).collect();
                let sizes: Vec<usize> = (0..3).map(|_| (rand() % 4 + 1) as usize).collect();
                assert_eq!(
                    tally(&data, mb(enc), true),
                    count_in_pieces(&data, mb(enc), true, &sizes),
                    "{enc} veri={data:02x?} parcalar={sizes:?}"
                );
            }
        }

        assert!(system_locale::load(c"C"));
    }

    // --- Argümanlar ---

    #[test]
    fn bayrak_yoksa_varsayilan_lwc() {
        let (o, f) = parse_args(&os(&["test.txt"])).unwrap();
        assert!(o.lines && o.words && o.bytes && !o.chars && !o.longest);
        assert_eq!(f, os(&["test.txt"]));
    }

    #[test]
    fn birlesik_bayraklar() {
        let (o, f) = parse_args(&os(&["-lw"])).unwrap();
        assert!(o.lines && o.words && !o.bytes && !o.chars);
        assert!(f.is_empty()); // dosya yok -> stdin
    }

    #[test]
    fn l_buyuk_bayragi() {
        let (o, _) = parse_args(&os(&["-L"])).unwrap();
        assert!(o.longest && !o.lines && !o.words && !o.bytes); // varsayılanları kapatır
        let (o, _) = parse_args(&os(&["-Lm"])).unwrap();
        assert!(o.longest && o.chars);
    }

    #[test]
    fn c_ve_m_birbirini_iptal_eder() {
        let (o, _) = parse_args(&os(&["-cm"])).unwrap();
        assert!(o.chars && !o.bytes);
        let (o, _) = parse_args(&os(&["-m", "-c"])).unwrap();
        assert!(o.bytes && !o.chars);
    }

    #[test]
    fn dosyadan_sonraki_bayrak_dosya_adidir() {
        let (o, f) = parse_args(&os(&["a.txt", "-l"])).unwrap();
        assert!(!o.chars && o.lines && o.words && o.bytes); // varsayılan
        assert_eq!(f, os(&["a.txt", "-l"]));
    }

    #[test]
    fn cift_tire_bayraklari_bitirir() {
        let (o, f) = parse_args(&os(&["-l", "--", "-w"])).unwrap();
        assert!(o.lines && !o.words);
        assert_eq!(f, os(&["-w"]));
    }

    #[test]
    fn tek_tire_dosya_adidir() {
        let (_, f) = parse_args(&os(&["-"])).unwrap();
        assert_eq!(f, os(&["-"]));
    }

    #[test]
    fn bilinmeyen_bayrak_hata() {
        assert_eq!(parse_args(&os(&["-x"])).unwrap_err(), b'x');
        assert_eq!(parse_args(&os(&["-lx"])).unwrap_err(), b'x');
        assert_eq!(parse_args(&os(&["--help"])).unwrap_err(), b'-');
    }

    #[test]
    fn utf8_olmayan_arguman_cokertmez() {
        let bad = OsString::from(OsStr::from_bytes(b"\xff.txt"));
        let (_, f) = parse_args(&[bad.clone()]).unwrap();
        assert_eq!(f, vec![bad]);
    }

    // --- Çıktı ---

    #[test]
    fn buyuk_sayilar_birbirine_yapismaz() {
        let c = Counts { bytes: 100_000_001, ..Default::default() };
        let opts = Options { lines: true, bytes: true, ..Default::default() };
        assert_eq!(format_line(&c, &opts, Some(OsStr::new("x"))), b"       0 100000001 x\n");
    }

    #[test]
    fn sutun_sirasi() {
        let c = Counts { lines: 1, words: 2, chars: 3, bytes: 4, longest: 5 };
        let opts = Options { lines: true, words: true, chars: true, longest: true, bytes: false };
        assert_eq!(format_line(&c, &opts, None), b"       1       2       3       5\n");
    }

    #[test]
    fn boyut_kisayolu_ne_zaman_kullanilir() {
        let opts = |s: &str| parse_args(&os(&[s])).unwrap().0;
        assert!(size_is_enough(&UTF8, &opts("-c")));
        assert!(size_is_enough(&C, &opts("-m"))); // tek baytlık: karakter = bayt
        assert!(!size_is_enough(&UTF8, &opts("-m"))); // UTF-8: çözmek gerekir
        assert!(!size_is_enough(&UTF8, &opts("-cl")));
        assert!(!size_is_enough(&UTF8, &opts("-cw")));
        assert!(!size_is_enough(&UTF8, &opts("-cL")));
    }

    #[test]
    fn kapali_stdouta_yazilmadikca_hata_yok() {
        let closed = || Err(io::Error::from_raw_os_error(9)); // EBADF
        assert!(Output::new(closed()).finish().is_none()); // hiç yazılmadı: sorun yok
        let mut out = Output::new(closed());
        out.write_line(b"x\n");
        assert!(out.finish().is_some()); // yazılmaya çalışıldı: hata
    }

    #[test]
    fn sadece_c_dosyayi_okumadan_boyutu_verir() {
        let path = env::temp_dir().join(format!("ccwc_test_{}.txt", std::process::id()));
        std::fs::write(&path, "merhaba dünya\n").unwrap();
        let only_c = Options { bytes: true, ..Default::default() };
        let all = Options { lines: true, words: true, bytes: true, ..Default::default() };
        let (fast, _) = count_file(path.as_os_str(), &UTF8, &only_c).unwrap();
        let (slow, _) = count_file(path.as_os_str(), &UTF8, &all).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(fast.bytes, 15);
        assert_eq!(fast.bytes, slow.bytes);
    }

    #[test]
    fn hata_mesajindan_os_error_atilir() {
        let e = io::Error::from_raw_os_error(2);
        assert_eq!(error_message(&e), "No such file or directory");
    }

    // --- Locale ---

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_locale_dosyalari() {
        let enc = |n: &str| encoding_of_locale(OsStr::new(n));
        assert_eq!(enc("tr_TR.UTF-8"), Encoding::Utf8);
        assert_eq!(enc("tr_TR"), Encoding::Utf8); // uzantısız da UTF-8
        assert_eq!(enc("UTF-8"), Encoding::Utf8);
        assert_eq!(enc("C"), C_LOCALE);
        assert_eq!(enc("en_US.utf8"), C_LOCALE); // macOS'ta geçersiz
        assert_eq!(enc("xx_XX.UTF-8"), C_LOCALE); // yok
        assert_eq!(enc("../../etc"), C_LOCALE); // güvenlik
        assert_eq!(enc("tr_TR.ISO8859-9"), C_LOCALE);
        assert_eq!(enc("kk_KZ.PT154"), Encoding::SingleByte { nbsp_is_space: true });
        assert_eq!(enc("ja_JP.SJIS"), Encoding::Multibyte("MSKanji".to_string()));
        assert_eq!(enc("zh_CN.GB18030"), Encoding::Multibyte("GB18030".to_string()));
    }
}
