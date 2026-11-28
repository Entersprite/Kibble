import json


def step(kind, **fields):
    return {"input": kind, **fields}


def header(sid):
    return json.dumps([[0, ["c", sid]]], ensure_ascii=False)


def frame(entries):
    body = json.dumps(entries, ensure_ascii=False, separators=(",", ":"))
    return frame_text(body)


def frame_text(text):
    return f"{len(text.encode('utf-16-le')) // 2}\n{text}"


def record(name, steps):
    print(json.dumps({"name": name, "stdin": json.dumps(steps) + "\n"}))


def body(entries):
    return step("body", text=frame(entries))


handshake = [step("connect"), step("registered")]
live = [*handshake, step("open", text=header("fixture-sid"))]

record("idle-ignores-unrelated-work", [step("retry"), step("registered"), body([[1, []]]), step("end")])
record("single-registration", [step("connect"), step("connect"), step("registered"), step("registered")])
record("200-with-no-sid", [*handshake, step("open"), step("registered"), step("retry")])
record("200-with-empty-sid", [*handshake, step("open", text=header("")), step("end"), step("open")])
for name, value in {"invalid-json": "{", "wrong-shape": "[]", "numeric-sid": header(7), "empty-header": ""}.items():
    record(f"200-with-{name}", [*handshake, step("open", text=value), step("open", text=header("late"))])

for status in [199, 201, 400, 401, 403, 404, 429, 499, 500, 503, 599, 600]:
    record(f"http-{status}", [*handshake, step("open", status=status, text="{"), step("retry"), step("registered")])

record("clean-end-carries-highest-aid", [*live, body([[19, ["noop"]], [9, ["message"]]]), step("end"), step("open"), step("end")])
record("new-sid-clears-aid", [*live, body([[100, []]]), step("end"), step("open", text=header("other")), body([[2, []]]), step("end")])
record("equivalent-sid-retains-aid", [*handshake, step("open", text=header("é")), body([[10, []]]),
                                      step("end"), step("open", text=header("e\u0301")), step("end")])
record("same-sid-retains-aid", [*live, body([[19, []]]), step("open", text=header("fixture-sid")), step("end")])

for control in ["close", "stop"]:
    record(f"{control}-drops-suffix", [*live, body([[4, ["event"]], [20, [control]], [30, ["late"]]]),
                                       step("end"), step("retry")])
    record(f"{control}-at-head", [*live, body([[20, [control]], [30, []]])])
    record(f"{control}-as-data", [*live, body([[10, [control, "more"]], [11, {"note": control}]]), step("end")])

payload = frame([[6, ["𝄞 café", {"value": 9007199254740993}]], [8, ["noop"]]])
record("split-unicode-frame", [*live, step("body", text=payload[:8]), step("body", text=payload[8:]), step("end")])
record("partial-frame-dropped-on-reopen", [*live, step("body", text=payload[:12]), step("end"), step("open"),
                                          body([[5, ["event"]]]), step("end")])
record("partial-frame-dropped-on-retry", [*live, step("body", text=payload[:12]), step("timeout"), step("retry"),
                                         step("registered"), step("open", text=header("replacement")), body([[5, []]])])
record("bad-second-frame-withholds-first", [*live, step("body", text=frame([[5, []]]) + frame([["bad aid", []]]))])
record("bad-length", [*live, step("body", text="length\n[[10,[]]]"), step("retry")])
record("empty-array", [*live, body([]), step("end")])
record("stop-stays-terminal", [*live, step("stop"), step("disconnect"), step("connect"), body([[1, []]])])
record("explicit-disconnect-stays-closed", [*live, step("disconnect"), step("timeout"), step("retry"), step("open")])
record("offline-awaits-network", [*live, step("offline"), step("retry"), step("registered"),
                                  step("open", text=header("after")), step("transport"), step("retry")])
record("closed-server-is-reported-on-reconnect", [*live, step("close"), step("retry"), step("registered")])
record("malformed-detail-is-preserved", [*live, step("malformed", text="synthetic frame error"), step("disconnect")])

unclean = [step("timeout"), step("retry"), step("registered"), step("open", text=header("next"))]
record("repeated-open-with-no-clean-end", [*live, *(unclean * 80), step("end"), step("timeout")])

for aid in [
    "0", "-0", "9007199254740993", "9223372036854775807", "-9223372036854775808",
    "9223372036854775808", "18446744073709551616", "-9223372036854775809",
    "1.0", "1e2", "1e-400", "1e400", "9223372036854775807.0", "9007199254740992.1",
    "0.75", "true", "null", '"7"', "01", "-01",
]:
    text = "[[" + aid + ",[1,2.5]]]"
    record(f"aid-{aid}", [*live, step("body", text=frame_text(text)), step("end")])

for name, text in {
    "trailing-commas": '[[4,{"k":[1,false,],},],]',
    "unicode-escapes": r'[[8,{"\u00e9":"\uD834\uDD1E","quotes":"\"\\\/"}]]',
    "bad-surrogate": r'[[8,["\uD800"]]]',
    "huge-value": '[[4,[1e400]]]',
    "invalid-ignored-value": '[[4,[],1e400]]',
    "shape-and-invalid-number": '[[false,[]],[7,[1e400]]]',
    "missing-pair": '[[1,[]],[7]]',
    "invalid-last-delimiter": '[[1,[]],[7,[]}',
    "trailing-document": '[[1,[]]] true',
    "embedded-bom": '\ufeff[[1,[]]]',
    "deep-value": '[[7,' + '[' * 140 + '0' + ']' * 140 + ']]',
}.items():
    record(f"json-{name}", [*live, step("body", text=frame_text(text)), step("end")])

record("escaped-sid", [*handshake, step("open", text=r'[[0,["c","\u00e9\/\uD834\uDD1E"]],]'), step("end")])
record("bad-ignored-header-value", [*handshake, step("open", text='[[0,["c","visible"]],[2,1e400]]')])
