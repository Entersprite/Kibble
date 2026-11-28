import itertools
import json
import random


def varint(value):
    buf = bytearray()
    while value >= 128:
        buf.append(value & 127 | 128)
        value >>= 7
    return bytes(buf) + bytes([value])


def num(field, value):
    return varint(field << 3) + varint(value)


def part(field, value=b""):
    if isinstance(value, str):
        value = value.encode()
    return varint(field << 3 | 2) + varint(len(value)) + value


def case(name, *rows):
    print(json.dumps({"name": name, "stdin": "".join(rows)}))


def read(data):
    return "read " + data.hex() + "\n"


def space(active, saved=None, info=b""):
    return part(6, (part(11, active) if active is not None else b"") + info) + (
        part(15, saved) if saved is not None else b""
    )


def preset(value, state):
    return part(51, num(1, value) + num(2, state))


case("before-snapshot", "before\n")
case("setting-masks", *(f"setting {setting} {enabled} {scope}\n"
     for setting, enabled, scope in itertools.product(range(8), (0, 1), ("spaces/demo", "foreign", "spaces/a-b_c"))))
case("access-masks", *(f"preset {preset} {scope}\n"
     for preset, scope in itertools.product(("open", "trusted", "restricted"), ("spaces/demo", "spaces/a/b"))))
case("absent-and-malformed-settings", *(read(data) for data in (
    b"", b"\x80", space(None), space(b""), space(b"\x80"), space(b"", b"\x80"), space(num(7, 1) * 2),
    space(num(7, 2)), space(num(9, 1)), space(num(9, 2)), space(part(9)), space(b"") * 2,
    space(b"", info=part(11, b"")),
)))
for tag in (3, 5, 6, 7, 9, 11, 22, 38):
    case(f"active-field-{tag}", *(read(space(num(tag, value))) for value in (0, 1, 2, 3, 4)),
         read(space(num(tag, 1) * 2)), read(space(part(tag, b""))))
case("active-default-needs-saved-evidence", *(read(space(active, saved)) for active, saved in itertools.product(
    (None, b"", num(11, 0), num(11, 1), num(11, 2), part(11), num(11, 0) * 2),
    (None, b"", num(10, 0), num(10, 1), num(10, 0) * 2))))
case("join-requests-scaling", *(read(space(num(12, access) + num(40, knock) + scaling,
                                               num(11, access) + num(38, knock)))
     for access, knock, scaling in itertools.product((0, 1, 2, 3, 4), (0, 1, 2, 3),
         (b"", num(49, 0), num(49, 1), num(49, 2), part(49), num(49, 0) * 2))))
case("available-presets", *(read(space(b"", info=info)) for info in (
    b"", num(27, 3), num(27, 1) + part(27, b"\x02\x03\x04"), part(27, b"\x80"), part(27, b"") * 33,
    num(27, 1) * 32 + part(27), num(27, 1) * 32 + part(27, b"\x03"), num(27, 1) * 33,
    preset(1, 1) + preset(2, 0) + preset(3, 1), preset(1, 1) + preset(1, 0),
    preset(100, 1) + preset(100, 1), preset(3, 0) + num(27, 3), num(51, 1) + num(27, 1),
    preset(2, 1) + b"\x80", preset(3, 1) + part(51, num(1, 1)), preset(2, 1) + part(51, b"\x80"),
    b"".join(preset(index, 1) for index in range(32)), b"".join(preset(index, 1) for index in range(33)),
)))
case("continuous-chat-resources", *(read(space(b"", info=part(34, part(1, resource)))) for resource in (
    "", "stream", "a-1_B", "spaces/foreign", "a" * 128, "a" * 129, "a/b", "ws a", "\ufeffstream", "é",
)), read(space(b"", info=part(34, part(1, "first") * 2))))

for role in (0, 1, 3, 5, 9):
    case(f"permissions-{role}", *(f"permissions {role} {chat} {lock} {mic} {camera} {screen}\n"
         for chat, lock, mic, camera, screen in itertools.product(
             ("-", 0, 1), (0, 1), ("-", 0, 1), ("-", 0, 1), ("-", 0, 1))))
    case(f"revision-{role}", *(f"revision {prior} {role} {revision} {current} {enabled}\n"
         for prior, revision, current, enabled in itertools.product(("-", 0, 15), (0, 14, 15, 16), (0, 1, 3, 5), (0, 1))))


def actions(role=0, flags=(), unavailable=(), denied=(), preset=None, presets=()):
    value = dict(role=role, flags=sorted(flags), unavailable=sorted(unavailable), denied=sorted(denied),
                 preset=preset, presets=list(presets))
    return "actions " + json.dumps(value).encode().hex() + "\n"


base = ["settings", "managed", "remove", "pin", "joiningKnown", "requestsKnown",
        "allowChatMessages", "allowScreenSharing", "allowMicrophone", "allowCamera",
        "keepHand", "channels", "messages", "reactions", "captions",
        "chat", "waitingChat", "polls", "questions", "open"]
for role in (0, 1, 3, 5, 9):
    case(f"actions-by-role-{role}", actions(role), actions(role, base),
         actions(role, base, preset="trusted", presets=("open", "trusted", "restricted")),
         actions(role, set(base) - {"managed"}, preset="trusted", presets=("open",)),
         actions(role, [*base, "waiting"], preset="trusted", presets=("trusted",)),
         actions(role, [*base, "closing", "locked"], unavailable=(1,), denied=("recording", "notes")))
for field in (1, 2, 3, 4, 5, 6, 7, 8, 9):
    case(f"resource-unavailable-{field}", *(actions(role, base, unavailable=(field,)) for role in (1, 5)))
rng = random.Random(768)
for case_id in range(8):
    case(f"mixed-capabilities-{case_id}", *(actions(rng.choice((0, 1, 3, 5)), [
        flag for flag in (*base, "closing", "locked", "waiting") if rng.random() < 0.5
    ], [field for field in range(1, 10) if rng.random() < 0.2], [
        action for action in ("allowCamera", "setMeetingMessagePin", "chat", "createPoll", "refresh") if rng.random() < 0.5
    ], "restricted", ("open", "trusted", "restricted")) for _ in range(5)))
