import json


def varint(value):
    parts = bytearray()
    while value >= 128:
        parts.append(value & 127 | 128)
        value >>= 7
    return bytes(parts) + bytes([value])


def num(tag, value):
    return varint(tag << 3) + varint(value)


def part(tag, value=b""):
    if isinstance(value, str):
        value = value.encode()
    return varint(tag << 3 | 2) + varint(len(value)) + value


def row(op, value=b""):
    return f"{op} {value.hex()}\n"


def case(name, *rows):
    print(json.dumps({"name": name, "stdin": "".join(rows)}))


def name(value):
    return part(1, value)


def full(tag, version, *rows, metadata=None, extra=b""):
    if metadata is None:
        metadata = num(1, version) if version is not None else b""
    return part(tag, part(2, part(1, metadata) + b"".join(part(2, item) for item in rows) + extra))


def observe(label, *frames):
    case(label, *(row(kind, frame) for kind in ("strict", "isolate") for frame in frames))


space = full(1, 2, name("spaces/demo"))
polls = full(4, 9, name("pollSeries/global/polls/one"), name("spaces/demo/polls/two"))
questions = full(6, 10, name("questionSeries/global/questions/one"))
people = full(9, 11, name("spaces/demo/person"))
case("sync-requests", row("sync", b"spaces/demo"), row("sync", b""), row("sync", b"spaces/a-b_c"))
observe("complete-addressed-collections", space + polls + questions + people + full(3, 0, name("opaque-message"))
        + full(5, 0, name("pollSeries/global")) + full(7, 0, name("questionSeries/global")) + full(8, 0),
        full(4, None), b"", space + part(4, part(1)))
observe("collection-versions", *(full(4, version, name("spaces/demo/poll"))
        for version in (None, 0, 1, (1 << 63) - 1, 1 << 63, (1 << 64) - 1)),
        full(4, 1, metadata=num(1, 0) * 2), full(4, 1, metadata=part(1)), full(4, 1, metadata=b"\x80"))
observe("outer-shape", b"\x80", space + part(7, b"\x80"), space * 2,
        part(4, part(1) + part(2)), part(4, num(1, 1)), part(4, num(2, 1)), space + num(4, 1), part(4, b""))
observe("singleton-scope", full(1, 0, name("spaces/other")), full(1, 1, name("spaces/demo"), name("spaces/demo")),
        full(1, 1), full(1, 1, b"\x80"), full(1, 1, name("\ufeffspaces/demo")), full(8, 2, b"", b""))
observe("optional-failure-isolation", space + full(4, 1, name("pollSeries/other/polls/p"), name("spaces/foreign/p"))
        + questions, full(3, 1, name("opaque")) + full(6, 0, b"\x80") + people,
        people + full(9, 11, name("spaces/demo/another")))
observe("global-and-space-names", *(polls + full(6, 4, name(value)) for value in (
    "questionSeries/global/questions/one", "questionSeries/global/questions/", "questionSeries/x/polls/y",
    "questionSeries/x-y/questions/one_two", "spaces/other/questions/one", "spaces/demo/../questions/one",
    "spaces/demo/questions/é", "spaces/demo/", "spaces/demo/questions/abc\x00", "spaces/demo/questions/abc\n",
)), full(3, 4, name("opaque..message")), full(4, 3, name("spaces/demo/" + "a" * 501)))
observe("duplicate-and-limits", full(4, 8, name("spaces/demo/p"), name("spaces/demo/p")),
        full(4, 8, *[name(f"spaces/demo/p{i}") for i in range(256)]),
        full(4, 8, *[name(f"spaces/demo/p{i}") for i in range(257)]), full(4, 7, extra=num(2, 1)))
observe("breakout-scope", *(full(8, 9, part(4, name(value))) for value in (
    "d57dd778-dbd1-4854-bc05-b499ae0af816", "not-a-resource", "spaces/foreign/rooms/x",
    "spaces/demo/rooms/x", "spaces/demo/rooms/..", "spaces/demo/rooms/x#",
)), full(8, 9, part(4, name("spaces/demo/rooms/x")) * 2),
        full(8, 9, b"".join(part(4, name(f"spaces/demo/rooms/{i}")) for i in range(101))))

first = "10000000-0000-0000-0000-000000000001"
second = "10000000-0000-0000-0000-000000000002"
third = "10000000-0000-0000-0000-000000000003"


def confirmation(action, state=None, baseline=(), **arguments):
    request = dict(action=action, enabled=True, text="", options=[], selections=[], participantIDs=[])
    request.update(arguments)
    state = {} if state is None else state
    observed = dict(artifacts=[], questions=[], polls=[], rooms=[])
    observed.update(state)
    return row("confirm", json.dumps(dict(activity=request, state=observed, baseline=baseline)).encode())


for phase in ("unknown", "starting", "active", "stopped", "preconfigured"):
    artifact = {"artifacts": [dict(kind="recording", phase=phase, recordingCaptionLanguage="en-US")]}
    case(f"artifact-{phase}", *(confirmation("recording", artifact, enabled=enabled, recordingCaptionLanguage=language)
         for enabled in (False, True) for language in (None, "en-US", "de-DE")))
case("attendance", *(confirmation("attendance", {"attendanceReportEnabled": observed}, enabled=expected)
     for expected in (False, True) for observed in (None, False, True)))
poll = dict(id=first, question="Café?", options=["Oui", "Non"], resultsVisible=None, isOpen=True, selections=[1, 0])
for label, settings in (
    ("unpublished", {}), ("visible", {"resultsVisible": True}), ("hidden", {"resultsVisible": False}),
    ("closed", {"isOpen": False}), ("no-selections", {"selections": []}),
):
    observed = {"polls": [dict(poll, **settings)]}
    case(f"poll-{label}",
         confirmation("createPoll", observed, text="Cafe\u0301?", options=["Oui", "Non"]),
         confirmation("createPoll", observed, [first], text="Café?", options=["Oui", "Non"]),
         confirmation("createPoll", observed, text="Café?", options=["Non", "Oui"]),
         confirmation("sharePollResults", observed, resourceID=first),
         confirmation("sharePollResults", observed, resourceID=first, enabled=False),
         confirmation("closePoll", observed, resourceID=first),
         confirmation("votePoll", observed, resourceID=first, selections=[1, 0]),
         confirmation("votePoll", observed, resourceID=first, selections=[0, 1]),
         confirmation("votePoll", observed, resourceID=second, selections=[]))
for answered, voted in ((False, False), (True, False), (False, True), (True, True)):
    observed = {"questions": [dict(id=first, text="Ask", isAnswered=answered, hasVoted=voted)]}
    case(f"question-{answered}-{voted}", confirmation("askQuestion", observed, text="Ask"),
         confirmation("askQuestion", observed, [first], text="Ask"),
         confirmation("answerQuestion", observed, resourceID=first),
         confirmation("voteQuestion", observed, resourceID=first),
         confirmation("voteQuestion", observed, resourceID=first, enabled=False),
         confirmation("voteQuestion", observed, resourceID=second))
for label, rooms in (
    ("none", []),
    ("open", [dict(id=first, name="Café", isOpen=True, participants=[second, third])]),
    ("closed", [dict(id=first, name="Café", isOpen=False, participants=[second])]),
    ("mixed", [dict(id=first, name="Café", isOpen=True, participants=[third, second]),
               dict(id=second, name="Other", isOpen=False, participants=[])]),
):
    observed = {"rooms": rooms}
    case(f"room-{label}", confirmation("createRooms", observed, options=["Cafe\u0301"]),
         confirmation("createAndOpenRooms", observed, options=["Café", "Other"]),
         confirmation("createAndOpenRooms", observed, [first], options=["Café"]),
         confirmation("createRooms", observed, options=[]), confirmation("openRooms", observed),
         confirmation("closeRooms", observed),
         confirmation("assignRoom", observed, resourceID=first, participantIDs=[third, second, second]),
         confirmation("assignRoom", observed, resourceID=first, participantIDs=[third]),
         confirmation("assignRoom", observed, resourceID=third, participantIDs=[]))
