import json
import random


def varint(value):
    result = bytearray()
    while value >= 128:
        result.append((value & 127) | 128)
        value >>= 7
    result.append(value)
    return bytes(result)


def number(tag, value):
    return varint(tag << 3) + varint(value)


def payload(tag, value=b""):
    if isinstance(value, str):
        value = value.encode()
    return varint(tag << 3 | 2) + varint(len(value)) + value


def read(operation, data=b"", sequence=17, suffix=""):
    if isinstance(data, str):
        data = data.encode()
    return f"{operation} {sequence} {data.hex()}{suffix}\n"


def case(name, *lines):
    print(json.dumps({"name": name, "stdin": "".join(lines)}))


for sequence in (0, 1, 127, 128, (1 << 64) - 1):
    case(
        f"outgoing-{sequence}",
        *(read(op, text, sequence) for op in ("chat", "wait", "pin", "unpin")
          for text in ("Hello", "à l’écran\nこんにちは", "", "\u200b", "\0")),
        *(read("react", emoji, sequence) for emoji in ("👍", "❤️", "🎉", "🔥", "")),
        read("subscribe", sequence=sequence), read("disable", sequence=sequence),
        read("configure", "en-GB", sequence, " " + "fr-FR".encode().hex()),
        read("auto", "es", sequence, " " + "de".encode().hex()),
        read("configure", "en US", sequence, " " + "fr".encode().hex()),
    )

case("text-limits",
     *(read(op, "A" * length) for op, lengths in (("chat", (3999, 4000, 4001)), ("pin", (511, 512, 513)))
       for length in lengths))
identity = number(1, 17)
for recipient in (None, 0, 1, 2, 4, 5, 127):
    audience = b"" if recipient is None else number(10, recipient)
    message = payload(1, "message-1") + number(6, 1) + audience + payload(5, payload(1, "hello"))
    update = payload(1, message) + payload(5, "38-5")
    body = identity + payload(4, update)
    pin = payload(1, message + number(7, 1)) + payload(5, "38-5")
    case(
        f"chat-audience-{recipient}",
        read("facts", message),
        read("facts", message + payload(4, number(1, 12) + number(2, 567))),
        read("receipt", payload(1, body)),
        read("receipt", payload(1, body), 18),
        read("receipt", payload(1, body + payload(2, number(1, 7)))),
        read("pinreply", payload(1, identity + payload(5, pin)), suffix=" " + "message-1".encode().hex()),
        read("pinreply", payload(1, identity + payload(5, pin)), suffix=" " + "other".encode().hex()),
    )
case(
    "chat-receipt-variants",
    *(read("receipt", payload(1, identity + value)) for value in (
        b"", payload(2), number(2, 0), payload(2, payload(1, "bad")),
        payload(4), payload(5), number(4, 0), payload(4, payload(1)),
        payload(4, payload(1, number(6, 1) + number(10, 2) + payload(1, " ") + payload(5, payload(1, " "))))
    )),
)
case(
    "caption-replies",
    *(read("capreply", payload(2, identity + result + retry))
      for result in (b"", payload(3), payload(4), payload(2), payload(2, number(1, 7)),
                     payload(3) + payload(4), number(3, 1), payload(4, b"\x00"),
                     payload(2, number(1, 0)) + payload(3))
      for retry in (b"", number(10001, 0), number(10001, 1), payload(10001))),
)

language_rows = payload(1, "en-GB") + payload(2, "fr-FR") + payload(1, "en-GB")
for row in (payload(1, "en-GB") + payload(2, "fr-FR"),
            payload(1, "en-GB") + payload(3, "de") + payload(2, "en-GB"),
            payload(1, "es") + payload(2, "pt-BR"),
            payload(1, "fi") + payload(2, "fi")):
    language_rows += payload(3, row)
settings = payload(1, number(2, 7) + payload(4, language_rows))
caption = (number(1, (1 << 32) - 1) + payload(3, "deux\nlignes") + payload(4, "fr-FR")
           + payload(5, "en-GB"))
update = payload(1, number(1, 3) + number(2, 4) + payload(3, caption) + number(10000, 1))
deletion = payload(4, number(1, 3) + number(2, 5) + number(3, 1))
case("captions", read("updates", settings + update + deletion),
     read("updates", payload(1, payload(3, b"\x00")) + settings + update),
     read("updates", payload(1, payload(4, payload(3, payload(1, "bad lang")))) + update),
     read("updates", (update + deletion) * 65))
case("languages", read("languages", language_rows), read("languages", b""),
     read("languages", payload(1, b"\xc0\xaf") + payload(1, "es")),
     read("languages", payload(3, payload(1, "invalid tag"))),
     read("languages", payload(1, "es") * 513))
reactions = payload(1, payload(1, payload(1, "👍") + payload(6, payload(1, "device") + payload(2, "Person"))))
case("reactions", read("reactions", reactions), read("reactions", b""),
     read("reactions", payload(1, payload(1, payload(1, "👍") + payload(6, payload(1, b"\xc0\xaf"))))))
for op, frame in (("updates", settings + update + deletion), ("reactions", reactions)):
    case(f"truncated-{op}", *(read(op, frame[:length]) for length in range(len(frame) + 1)))
rng = random.Random(81)
for group in range(8):
    case(f"malformed-{group}", *(read(op, rng.randbytes(n))
         for n in range(1, 21) for op in ("updates", "receipt", "reactions", "capreply")))
