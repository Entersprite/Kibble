import json
import random


def varint(value):
    result = bytearray()
    while value >= 128:
        result.append((value & 127) | 128)
        value >>= 7
    result.append(value)
    return bytes(result)


def num(tag, value):
    return varint(tag << 3) + varint(value)


def part(tag, value=b""):
    if isinstance(value, str):
        value = value.encode()
    return varint(tag << 3 | 2) + varint(len(value)) + value


def row(op, value=b"", arg=17):
    return f"{op} {arg} {value.hex()}\n"


def case(name, *lines):
    print(json.dumps({"name": name, "stdin": "".join(lines)}))


config = part(1, num(2, 3))
name = part(1, "mediasessions/fixture")
case("media-envelopes", *(row("create", data) for data in (config, b"", b"\x80")),
     *(row("session", value) for value in (
         name + part(2, config) + part(3, b"client"),
         name + part(3, config), name + part(2), name + part(2, b"\x80"),
         name + part(2, config) + part(2, config),
         part(1, "mediasessions/other/child") + part(2, config),
         part(1, "mediasessions/" + "x" * 128) + part(2, config),
         part(1, "mediasessions/" + "x" * 129) + part(2, config),
     )),
     *(row("offers", data, gzip) for data in (config, b"", b"\x80") for gzip in (0, 1)))


def channel(label, identifier=12, extra=b""):
    return part(12, part(1, label) + num(3, identifier) + extra)


for index, choice in enumerate((
    b"", num(4, 0), num(4, 1), num(4, 2), num(5, 0), num(5, 65535),
    num(5, 65536), num(6, 0), num(5, 9) + num(6, 0) + num(4, 0),
    part(4) + num(6, 12), num(6, 6) + part(5),
    num(7, 0), num(7, 1), num(7, 2), part(7, b"\x01\x02"),
    part(7, b"\x02\x01"), part(7, b"\x01\x80"), part(7, b"\x01" * 9),
)):
    control = channel("dcrpc", extra=choice)
    caption = channel("captions_v2", extra=choice)
    case(f"channel-choice-{index}", row("control", control),
         row("activities", control + caption, 1),
         row("activities", caption, 1), row("activities", caption, 0))
case("descriptor-scope", *(row("control", value) for value in (
    b"", b"\x80", num(12, 7), channel("unused", 12) * 33,
    channel("dcrpc") + channel("dcrpc", 19),
    part(12, part(1, "dcrpc")), channel("dcrpc", 65535),
    channel("dcrpc", extra=num(2, 2)), channel("dcrpc", extra=num(3, 18)),
    channel("dcrpc", extra=part(1, "another")), channel("dcrpc", extra=b"\x80"),
    channel("dcrpc") + channel("unrelated", 65535, b"\x80"),
)), row("activities", channel("reactions") + channel("meet_messages", 13) + channel("captions_v2", 14), 1),
     row("activities", channel("reactions") + channel("meet_messages"), 1))
case("audio-requests", *(row(op, header, request) for op in ("mute", "register")
     for request in (0, 1, (1 << 32) - 1, 1 << 32) for header in (num(1, 1), b"", b"\x80")))


def reply(variant, operation, status=b"", request=17):
    return num(1, request) + part(4, status) + part(variant, operation)


scope = num(1, 2) + num(2, 1) + part(4, "stream")
legacy = part(1, num(1, 1))
source = part(8, part(1, varint(400_001)))
muted = part(10, num(1, 1))
for index, extra in enumerate((
    b"", part(3) + part(5), part(3, "fixture") + part(5, "conference"),
    part(3, "wrong"), num(3, 1), part(5, "wrong"), part(3) + part(3),
    part(4, "other"), part(10, num(1, 0)),
)):
    identity = scope + extra
    case(f"audio-scope-{index}",
         row("muted", reply(2, legacy + part(4, identity))),
         row("registered", reply(5, legacy + part(4, identity + source + muted))))
for index, packed in enumerate((
    part(1, varint(400_001)), num(1, 400_001), part(1, varint(1)),
    part(1, varint(400_001) + varint(400_001)), part(1, b"\x80"),
    part(1, b"\x81\x80\x80\x80\x80\x00"), b"",
)):
    case(f"ssrc-{index}", row("registered", reply(5, legacy + part(4, scope + muted + part(8, packed)))))
case("audio-acknowledgement", *(row("muted", response) for response in (
    reply(2, legacy), reply(2, legacy, num(1, 7)), reply(2, legacy, request=18),
    reply(5, legacy), reply(2, legacy) + part(3), reply(2, legacy + part(4, scope)),
    reply(2, part(1, num(1, 0))), reply(2, legacy + part(4, scope + muted)),
)), row("registered", reply(5, legacy)), row("matches", reply(5, legacy)))
rng = random.Random(763)
for group in range(5):
    case(f"malformed-{group}", *(row(op, rng.randbytes(n))
         for n in range(1, 25) for op in ("control", "activities", "session", "registered", "matches")))
