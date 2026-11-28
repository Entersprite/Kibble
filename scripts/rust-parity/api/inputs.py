import base64
import itertools
import json
import random


def case(name, *samples):
    stdin = "".join(json.dumps(sample, ensure_ascii=False) + "\n" for sample in samples)
    print(json.dumps({"name": name, "stdin": stdin}, ensure_ascii=False))


keys = ["", "a-._~Z19", "a b+=%&?", "café e\u0301 雪🦊", "\0\r\n\t:/#[]"]
for index, (account, counter, key) in enumerate(itertools.product(
    [None, 0, 2], [0, 1, -(1 << 63), (1 << 63) - 1], keys
)):
    case(f"request-{index}", {
        "account": account, "counter": counter, "key": key, "token": [None, "", "xsrf"][index % 3],
        "method": ["get_message", "create_topic", "a path/second"][index % 3],
        "body": [0, 8, 255] if index % 2 else [],
    })

for index, body in enumerate([
    b"", b"\x08\x03\x99", b"CAM=", b"CA M=\r\n", b"CAM", b"\t \r\n", b"=A==", b"AB==",
    b"AAAA====", b"AA==AAAA", b"AAAA====AAAA", b"AA==AA==", b"ABC\x00", b"AAAA\v", b"M--_",
]):
    case(f"response-{index}", {"body": list(body)})

randomizer = random.Random(689)
for index in range(15):
    body = randomizer.randbytes(index * 13 + 1)
    encoded = base64.b64encode(body)
    wrapped = b"\r\n".join(encoded[offset:offset + 37] for offset in range(0, len(encoded), 37))
    case(f"framing-{index}", {"body": list(body)}, {"body": list(encoded)}, {"body": list(wrapped)})
