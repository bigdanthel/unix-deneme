"""ccwc'yi macOS /usr/bin/wc ile rastgele girdilerle karşılaştırır.

Kullanım: python3 scripts/fuzz_vs_wc.py <ccwc yolu> <tekrar sayısı> <tohum>
Örnek:    python3 scripts/fuzz_vs_wc.py target/release/ccwc 3000 1

Her durumda rastgele dosya içerikleri, argümanlar ve locale seçilir; iki
programın stdout, stderr ve çıkış kodu karşılaştırılır. Fark bulunursa
örnekler geçici klasöre (ccwc_fail1, ...) kaydedilir.
"""
import os, random, shutil, subprocess, sys, tempfile

CCWC, N, SEED = os.path.abspath(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3])
rng = random.Random(SEED)

PIECES = [
    # ASCII ve boşluklar
    b"a", b"kelime", b"Z", b"1", b" ", b"  ", b"\t", b"\n", b"\r\n", b"\x0b", b"\x0c", b"\x00",
    # UTF-8: Türkçe, emoji, Unicode boşluklar
    *(s.encode() for s in ["ü", "ş", "ğ", "İ", "ı", "à", "€", "😀", " ", "　",
                           " ", "᠎", " ", " ", "\u0085", "﻿"]),
    # Geçersiz / yarım UTF-8
    b"\xa0", b"\x80", b"\xbf", b"\xc3", b"\xe2\x82", b"\xf0\x9f\x98", b"\xff", b"\xc0\x80",
    b"\xed\xa0\x80", b"\xf4\x90\x80\x80",
    # Doğu Asya kodlamalarına özgü diziler (SJIS, EUC, GB18030, Big5)
    b"\x81\x40", b"\x82\xa0", b"\x81", b"\x81\x7f", b"\xa1\xa1", b"\x8e\xb1", b"\x8f\xa1\xa1",
    b"\x81\x30\x81\x30", b"\x81\x30", b"\xa1\x40", b"\xa1", b"\xfd", b"\x8e", b"\x8f",
]

LOCALES = [
    {}, {"LC_ALL": "C"}, {"LC_ALL": "en_US.UTF-8"}, {"LANG": "tr_TR"},
    {"LC_CTYPE": "UTF-8"}, {"LC_ALL": "en_US.utf8"}, {"LC_ALL": "tr_TR.ISO8859-9"},
    {"LC_ALL": "kk_KZ.PT154"}, {"LC_ALL": "", "LANG": "tr_TR.UTF-8"},
    {"LC_CTYPE": "xx", "LANG": "tr_TR.UTF-8"},
    {"LC_ALL": "ja_JP.SJIS"}, {"LC_ALL": "ja_JP.eucJP"}, {"LC_ALL": "zh_CN.GB18030"},
    {"LC_ALL": "zh_CN.GBK"}, {"LC_ALL": "zh_CN.eucCN"}, {"LC_ALL": "zh_TW.Big5"},
    {"LC_ALL": "ko_KR.eucKR"},
]

def random_content():
    r = rng.random()
    if r < 0.05:
        return b""
    if r < 0.85:
        return b"".join(rng.choice(PIECES) for _ in range(rng.randint(1, 60)))
    # Büyük dosya: 64 KB parça sınırına çok baytlı / geçersiz bir şey denk gelsin
    size = rng.choice([65536, 131072, 200000])
    body = bytearray(b"".join(rng.choice(PIECES[:12]) for _ in range(size // 3)))[: size - 2]
    tail = rng.choice(["ü".encode(), "😀".encode(), b"\xe2\x82", b"\xa0", "　".encode(),
                       b"\x81\x40", b"\x8f\xa1\xa1", b"\x81\x30\x81\x30"])
    pos = 65536 - rng.randint(0, len(tail))
    body[pos:pos] = tail
    return bytes(body)

def random_args(files):
    args = []
    for _ in range(rng.randint(0, 3)):
        args.append("-" + "".join(rng.choice("lwcmL") for _ in range(rng.randint(1, 3))))
    if rng.random() < 0.05:
        args.append("-" + rng.choice("xq"))
    if rng.random() < 0.1:
        args.append("--")
    operands = []
    if rng.random() > 0.2:  # %20 stdin
        for _ in range(rng.randint(1, 3)):
            operands.append(rng.choice(files + ["yok.txt", "klasor", "-", "-l"]))
    if operands and rng.random() < 0.1:
        operands.insert(rng.randint(1, len(operands)), "-w")  # dosyadan sonra bayrak
    return args + operands

def run(cmd, env, stdin_data, cwd, close_fd):
    # stdin'i pipe yerine dosyadan ver: macOS wc, geçersiz bir bayt dizisi pipe
    # okuma sınırına denk gelince bir karakter kaçırabiliyor (wc'nin hatası).
    stdin_path = os.path.join(cwd, ".stdin")
    with open(stdin_path, "wb") as f:
        f.write(stdin_data)
    # close_fd: alt süreçte stdin (0) ya da stdout (1) kapatılsın mı?
    pre = (lambda: os.close(close_fd)) if close_fd is not None else None
    with open(stdin_path, "rb") as f:
        p = subprocess.run(cmd, stdin=f, capture_output=True, env=env, cwd=cwd, preexec_fn=pre)
    return p.stdout, p.stderr, p.returncode

def normalize_stderr(err, progs):
    lines = []
    for line in err.splitlines():
        if line.startswith(b"usage:"):
            line = b"usage"
        for prog in progs:
            if line.startswith(prog + b": "):
                line = b"P: " + line[len(prog) + 2:]
                break
        lines.append(line)
    return lines

def effective_flags(args):
    """getopt kurallarıyla hangi sayıların istendiğini bulur."""
    f = dict(l=False, w=False, c=False, m=False, L=False)
    for a in args:
        if a == "--" or not a.startswith("-") or a == "-":
            break
        for ch in a[1:]:
            if ch in "lwL": f[ch] = True
            elif ch == "c": f["c"], f["m"] = True, False
            elif ch == "m": f["m"], f["c"] = True, False
            else: return None
    return f

_cur_max_cache = {}
def is_single_byte_locale(env):
    """wc -m 'ü' (2 bayt) için 2 diyorsa locale tek baytlıktır."""
    key = tuple(sorted(env.items()))
    if key not in _cur_max_cache:
        out = subprocess.run(["/usr/bin/wc", "-m"], input="ü".encode(), capture_output=True, env=env).stdout
        _cur_max_cache[key] = out.split()[0] == b"2"
    return _cur_max_cache[key]

def known_wc_bug(args, env, a, b):
    """macOS wc hatası: tek baytlık locale'de -m ile -l ya da -L verilip -w
    verilmezse total satırında karakter sayısı 0 basılır. ccwc doğru toplamı
    basar; bunu fark saymıyoruz (ccwc'nin toplamının doğru olduğunu kontrol
    ederek)."""
    f = effective_flags(args)
    if not f or not is_single_byte_locale(env):
        return False
    if not (f["m"] and not f["w"] and (f["l"] or f["L"])):
        return False
    wa, wb = a[0].splitlines(), b[0].splitlines()
    if len(wa) != len(wb) or not wa or not wa[-1].endswith(b" total"):
        return False
    if wa[:-1] != wb[:-1] or a[2] != b[2]:
        return False
    ci = 1 if f["l"] else 0  # karakter sütununun yeri
    ta, tb = wa[-1].split(), wb[-1].split()
    others_same = all(x == y for k, (x, y) in enumerate(zip(ta, tb)) if k != ci)
    if not others_same or ta[ci] != b"0":
        return False
    return int(tb[ci]) == sum(int(line.split()[ci]) for line in wb[:-1])

work = tempfile.mkdtemp(dir=os.environ.get("TMPDIR"))
os.mkdir(os.path.join(work, "klasor"))
fails = 0
known_bugs = 0
for i in range(N):
    files = []
    for k in range(3):
        name = f"f{k}.txt"
        with open(os.path.join(work, name), "wb") as f:
            f.write(random_content())
        files.append(name)
    args = random_args(files)
    loc = rng.choice(LOCALES)
    env = {"PATH": "/usr/bin:/bin", **loc}
    stdin_data = random_content()
    close_fd = rng.choices([None, 0, 1], weights=[90, 5, 5])[0]
    a = run(["/usr/bin/wc"] + args, env, stdin_data, work, close_fd)
    b = run([CCWC] + args, env, stdin_data, work, close_fd)
    err_a = normalize_stderr(a[1], [b"/usr/bin/wc", b"wc"])
    err_b = normalize_stderr(b[1], [CCWC.encode(), b"ccwc"])
    same = a[0] == b[0] and a[2] == b[2] and err_a == err_b
    if not same and err_a == err_b and known_wc_bug(args, env, a, b):
        known_bugs += 1
        continue
    if not same:
        fails += 1
        if fails <= 8:
            d = os.path.join(tempfile.gettempdir(), f"ccwc_fail{fails}")
            shutil.rmtree(d, ignore_errors=True)
            shutil.copytree(work, d)
            open(os.path.join(d, "stdin.bin"), "wb").write(stdin_data)
            print(f"--- FARK #{fails}: args={args} env={loc} kapali_fd={close_fd} -> {d}")
            print(f"  wc  : out={a[0][:200]!r} err={a[1][:200]!r} exit={a[2]}")
            print(f"  ccwc: out={b[0][:200]!r} err={b[1][:200]!r} exit={b[2]}")
shutil.rmtree(work)
print(f"{N} durum denendi, {fails} fark, {known_bugs} kez bilinen wc total hatasi (ccwc dogru)")
