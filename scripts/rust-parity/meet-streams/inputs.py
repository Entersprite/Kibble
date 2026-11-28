import json
from itertools import permutations


def varint(value):
    parts = bytearray()
    while value >= 128:
        parts.append((value & 127) | 128)
        value >>= 7
    return bytes(parts) + bytes([value])


def num(field, value):
    return varint(field << 3) + varint(value)


def part(field, value=b""):
    if isinstance(value, str):
        value = value.encode()
    return varint(field << 3 | 2) + varint(len(value)) + value


def row(operation, value=b"", extra=b"", option="-", request=17):
    return f"{operation} {request} {option} {value.hex()} {extra.hex()}\n"


def case(name, *rows):
    print(json.dumps({"name": name, "stdin": "".join(rows)}))


def source(primary=4001, rtx=None):
    packed = varint(primary) + (varint(rtx) if rtx else b"")
    return part(1, packed) + (part(2, part(1, "FID") + part(2, packed)) if rtx else b"")


def stream(name="video", direction=1, kind=2, parent="fixture", conference="conference"):
    return (num(1, direction) + num(2, kind) + part(4, name)
            + (part(3, parent) if parent is not None else b"")
            + (part(5, conference) if conference is not None else b""))


def video(name="camera", primary=4001, rtx=4002, camera=1, mute=0, device="spaces/fixture/devices/camera", **scope):
    return (stream(name, **scope) + part(8, source(primary, rtx)) + num(11, camera)
            + part(10, num(1, mute)) + (part(6, device) if device is not None else b""))


def audio(name="microphone", mute=None, device="spaces/fixture/devices/mic", evidence=None, **scope):
    return (stream(name, kind=1, **scope) + (part(10, num(1, mute)) if mute is not None else b"")
            + (part(6, device) if device is not None else b"") + (part(8, evidence) if evidence is not None else b""))


def reply(variant, bodies, status=b"", legacy=1, request=17, extra=b""):
    return (num(1, request) + part(4, status)
            + part(variant, part(1, num(1, legacy)) + bodies) + extra)


def search(*streams):
    return reply(3, b"".join(part(2, stream) for stream in streams))


header = num(1, 1)
camera = video()
shown = search(camera)
case("context-boundaries", *(row("context", media, conf) for media, conf in (
    (b"mediasessions/fixture", b"conference"), (b"mediasessions/a-1_B", b"c/!"),
    (b"mediasessions/", b"conference"), (b"mediasessions/a/b", b"conference"),
    (b"mediasessions/" + b"a" * 128, b"c" * 128), (b"mediasessions/a", b"c" * 129),
    (b"mediasessions/a", b"white space"), (b"mediasessions/a", b""), (b"mediasessions/a", b"\xef\xbb\xbfraw"),
)))
case("exact-writes", *(row(operation, header, option=option, request=request)
     for operation in ("register", "mute", "search") for option in ("0", "1")
     for request in (0, 1, 17, (1 << 32) - 1, 1 << 32)))
case("write-header-bounds", *(row(operation, contents, option=option)
     for operation in ("register", "mute", "search") for option in ("0", "1")
     for contents in (b"", b"\x80", header, part(1, b"x" * 9997), part(1, b"x" * 9998))))
case("source-pairs", *(row("source", contents) for contents in (
    source(1), source((1 << 32) - 1), source(4001, 4002), source(0),
    source(4001, 4002) + num(1, 10), num(1, 4001) + part(1, varint(4002))
    + part(2, part(1, "FID") + num(2, 4002) + num(2, 4001)),
    part(1, varint(4002)) + num(1, 4001) + part(2, part(1, "\ufeffFID") + part(2, varint(4001) + varint(4002))),
    part(1, b"\x81\x80\x80\x80\x80\x00"), part(1, b"\x80"), num(2, 0),
    num(1, 4001) + part(2, b"\x80"), num(1, 4001) + part(1),
    num(1, 4001) * 2, num(1, 1 << 32), b"\x0d\x00\x00\x00\x00",
    source(4001, 4002) + part(2, part(1, "SIM")),
)))
up = stream(direction=2) + part(8, source(4001, 4002)) + part(10, num(1, 1))
case("upstream-receipts", *(row("check-up", reply(variant, echoes), option=option)
     for variant, option in ((2, "-"), (5, "0"), (5, "1"))
     for echoes in (b"", num(4, 0), part(4, up), part(4, up + num(11, 1)),
                    part(4, up + num(11, 2)), part(4, up + num(11, 0)),
                    part(4, up + part(3, "foreign")), part(4, up) * 2,
                    part(4, stream(direction=2) + part(10, num(1, 1)) + part(8, source(4001))))))
case("reply-scope", *(row("check-up", contents, option="0") for contents in (
    reply(5, b"", status=num(1, 2)), reply(5, b"", status=num(1, 0) * 2),
    reply(5, b"", status=part(1)), reply(5, b"", legacy=0),
    reply(5, b"", request=12), reply(5, b"", extra=part(2, b"")), reply(5, b"") + b"\x80",
)), row("check-up", reply(5, b"", request=0), option="0", request=0))
case("view-writes", *(row("view", hdr, offered, option=option, request=id)
     for hdr in (header, b"", b"\x80") for option in ("0", "1", "foreign") for id in (0, 17)
     for offered in (shown, search(video(device=None)), search(camera + part(6, "ambiguous")),
                     search(video(device="not-a-device")), search(video(device="")))))
case("view-receipts", *(row("check-view", reply(2, echo), shown, option=option)
     for option in ("-", "foreign")
     for echo in (b"", part(4, camera), part(4, camera) * 2, part(4, video(name="foreign")),
                  part(4, video(parent="foreign")), part(4, video(primary=4004)),
                  part(4, stream("camera", parent=None, conference=None) + part(8, source(4001, 4002))))))
for index, groups in enumerate((
    (camera,), (camera, video("screen", 5001, 5002, camera=0)), (video("screen", 5001, None, camera=0, mute=1),),
    (camera, video("screen", 5001, 5002, camera=0, mute=1)), (camera, video("other", 5001, 5002)),
    (camera, video("screen", 5001, 5002, camera=0), video("other", 6001, 6002, camera=0)),
    (camera, video("other", 5001, 4002)), (camera, video("camera", 5001, 5002)), (video(camera=3),),
    (video(mute=2),), (video(parent="foreign"),), (video(conference="foreign"),),
    (video(parent=None, conference=None, device=None),), (video(parent="\ufefffixture", conference=""),),
    (camera, stream("unsupported") + part(8, b"\x80")),
    (camera, stream("unsupported") + num(11, 2) + part(8, b"\x80")),
    (camera, stream("audio", kind=1, parent="foreign") + part(10, b"\x80")),
    (camera, stream("audio", direction=2, kind=1)), (video(name="space included"),),
    (video(name="a" * 129),), (video(name="a" * 128),),
)):
    case(f"downstream-selection-{index}", row("read", search(*groups)))
case("search-budget", row("read", search(*(video(f"camera-{i}", i + 1, None) for i in range(64)))),
     row("read", search(*(video(f"camera-{i}", i + 1, None) for i in range(65)))),
     row("anonymous-audio", search(*[audio()] * 65)))
for index, groups in enumerate((
    (camera,), (audio(),), (audio(mute=0),), (audio(mute=1, evidence=source(4001)),), (audio(mute=2),),
    (audio(mute=1, evidence=source(4001, 4002)),), (audio(mute=1, device=None),),
    (audio(mute=0, device="spaces/f/devices/x/child"),), (audio(mute=0, device="spaces/f!/devices/x"),),
    (audio(mute=1, device="\ufeffspaces/f/devices/x"),),
    (audio(mute=1), audio("other", mute=0, device="spaces/fixture/devices/other")),
    (audio(mute=2), audio("other", mute=0)), (audio(), camera),
    (audio(mute=0, parent=None, conference=None),), (audio(mute=0, conference="foreign"),),
    (audio(mute=0, device=None, parent="foreign"),), (audio() + num(10, 0),),
    (audio() + part(10),), (audio() + part(10, num(2, 0)),), (audio() + part(10, num(1, 0) * 2),),
)):
    case(f"microphone-observation-{index}", row("device-audio", search(*groups)),
         row("anonymous-audio", search(*groups)))
items = (part(2, camera), part(2, audio(mute=1)), part(2, video("presentation", 5001, 5002, camera=0)))
for index, order in enumerate(permutations(items)):
    frame = reply(3, b"".join(order), status=num(1, 0))
    case(f"mixed-observation-order-{index}", *(row(operation, frame) for operation in (
        "read", "device-audio", "anonymous-audio")))
