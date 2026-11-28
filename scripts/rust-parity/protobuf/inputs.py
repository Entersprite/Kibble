import json
import random


def case(name, *reads):
    stdin = "".join(f"{field} {limit} {bytes.fromhex(data).hex()}\n" for field, limit, data in reads)
    print(json.dumps({"name": name, "stdin": stdin}))


case("empty", (4, 0, ""))
case("types", (4, 16, "08 03 19 00 01 02 03 04 05 06 07 22 02 68 69 2d 00 01 02 03"))
case("duplicates", (4, 10, "20 01 20 02"), (4, 10, "22 00 22 02 68 69"))
case("removal-preserves-encodings", (4, 10, "88 00 83 00 a0 00 01 a2 06 02 00 ff"))
case("wrong-type-for-removal", (4, 10, "08 03 22 00"), (4, 10, "20 01 22 00"))
case("unknown-field-and-zero-tag", (100, 20, "a2 06 00 00 01 08 03"))
case("invalid-wire", *((4, 10, f"20 01 {32 | wire:02x} 00 20 02") for wire in (3, 4, 6, 7)))
case("wide-varint", (4, 10, "20 " + "ff " * 9 + "01"), (4, 10, "20 " + "ff " * 9 + "7f"))
case("wide-unterminated", (4, 10, "20 " + "80 " * 10 + "01"))
case("huge-length", (4, 10, "22 " + "ff " * 9 + "01"))
case("packed-limit", *((4, limit, "00 7f 80 01 ff 01") for limit in (-1, 0, 3, 4, 5)))

body = bytes.fromhex("20 ff ff ff ff ff ff ff ff ff 01 a2 06 02 03 04 19 00 01 02 03 04 05 06 07")
for cut in range(len(body) + 1):
    case(f"cut-{cut}", (4, 32, body[:cut].hex()), (100, 32, body[:cut].hex()))

randomizer = random.Random(51)
for batch in range(10):
    case(f"arbitrary-{batch}", *((4, 16, randomizer.randbytes(length).hex()) for length in range(1, 65)))
