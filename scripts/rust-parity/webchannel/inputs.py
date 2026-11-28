import json


def case(name, *reads):
    stdin = "".join((read.encode() if isinstance(read, str) else read).hex() + "\n" for read in reads)
    print(json.dumps({"name": name, "stdin": stdin}))


def frame(payload):
    return f"{len(payload.encode('utf-16-le')) // 2}\n{payload}".encode()


case("empty-read", "")
case("zero-and-adjacent", "0\n5\n[[0]]5\n[[1]]")
case("split-length", "0", "005\n[[0]]")
case("unfinished-tail", "5\n[[0]]9\n[[incom")
case("incomplete-declaration", "33554432\na")
case("maximum-exceeded", "33554433\na")
case("integer-overflow", "999999999999999999999999999999\n")
case("empty-prefix", "\n[[0]]")
case("negative-prefix", "-1\na")
case("positive-prefix", "+1\na")
case("whitespace-prefix", " 1\na")
case("crlf-prefix", "1\r\n", "x\n")
case("ascii-malformed", "5\n[[0]]oops\n")
case("nul-prefix", b"\x00\n[]")
case("grapheme-prefix", "e\u0301👩🏽‍💻\n")
case("unicode-digit", "２\n[]")
case("unicode-line-separator", "1\u2028a\n")
case("invalid-utf8-prefix", b"\xf0\x80\xff\n")
case("maximum-leading-zeroes", "0000000000000000000000033554432\n")
case("literal-replacement-scalar", "1\n�")
case("control-payload", frame("x\n\r\t\0y"))
case("one-byte-reads", *(bytes([byte]) for byte in frame("🙂é漢e\u0301") + frame("[]")))
for text in ["[[0,[\"😀\",\"é\"]]]", "👩🏽‍💻e\u0301漢", "A\nB"]:
    combined = frame(text) + frame("[]")
    for cut in range(len(combined) + 1):
        case(f"split-{text.encode().hex()[:8]}-{cut}", combined[:cut], combined[cut:])
