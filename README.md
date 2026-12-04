# ccwc

Unix'teki `wc` (word count) aracının Rust ile yazılmış bir kopyası.
[Coding Challenges: Build Your Own wc Tool](https://codingchallenges.fyi/challenges/challenge-wc) çalışması için yazıldı.

## Kurulum

[Rust](https://www.rust-lang.org/tools/install) kurulu olmalı.

```bash
cargo build --release
```

Program `target/release/ccwc` olarak oluşur.

## Kullanım

```bash
ccwc [-Lclmw] [dosya ...]
```

| Bayrak | Ne sayar? |
|---|---|
| `-c` | Bayt |
| `-l` | Satır |
| `-w` | Kelime |
| `-m` | Karakter |
| `-L` | En uzun satırın uzunluğu |

Bayrak verilmezse `-l -w -c` kullanılır. Dosya verilmezse stdin'den okunur.

```bash
$ ccwc test.txt
    7145   58164  342190 test.txt

$ cat test.txt | ccwc -l
    7145
```

## Test

```bash
cargo test
```

macOS'ta gerçek `wc` ile rastgele girdilerle karşılaştırmak için:

```bash
python3 scripts/fuzz_vs_wc.py target/release/ccwc 3000 1
```

## Lisans

[MIT](LICENSE)
