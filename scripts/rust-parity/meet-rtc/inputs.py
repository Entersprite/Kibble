import json
import random


def varint(value):
    chunks = bytearray()
    while value >= 128:
        chunks.append((value & 127) | 128)
        value >>= 7
    return bytes(chunks) + bytes([value])


def num(tag, value):
    return varint(tag << 3) + varint(value)


def part(tag, value=b""):
    if isinstance(value, str):
        value = value.encode()
    return varint(tag << 3 | 2) + varint(len(value)) + value


def row(offer, server=None, suite=1, bundled=False, control=False):
    fields = [str(suite), str(int(bundled)), str(int(control)), offer.encode().hex()]
    if server is not None:
        fields.append(server.hex())
    return " ".join(fields) + "\n"


def case(name, *lines):
    print(json.dumps({"name": name, "stdin": "".join(lines)}))


digest = ":".join(["AA"] * 32)
uri = "urn:ietf:params:rtp-hdrext:ssrc-audio-level"
transport = ["a=ice-ufrag:test", "a=ice-pwd:syntheticpassword12345678",
             "a=fingerprint:sha-256 " + digest, "a=setup:actpass"]
audio = ["m=audio 9 UDP/TLS/RTP/SAVPF 111 63 127", "a=mid:audio", "a=sendrecv",
         "a=rtpmap:111 OpUs/48000/2", "a=rtpmap:63 red/48000/2",
         "a=fmtp:111 minptime=10; useinbandfec=1", "a=fmtp:63 111/111",
         "a=extmap:1 " + uri]
application = ["m=application 9 UDP/DTLS/SCTP webrtc-datachannel", "a=mid:data", "a=sctp-port:5000"]


def sdp(lines, separator="\r\n"):
    return separator.join(lines) + separator


offer = sdp(["v=0"] + transport + audio)
bundle = sdp(["v=0", "a=group:BUNDLE audio data"] + transport + audio + application)

case("offer-ciphers-and-sctp", *(row(sdp, suite=suite, bundled=bundled, control=control)
     for sdp, bundled in ((offer, False), (bundle, True))
     for suite in (1, 2, 3) for control in (False, True)),
     row(bundle), row(offer, bundled=True), row("", control=True))
case("offer-line-endings", *(row(sdp(["v=0"] + transport + audio, ending))
     for ending in ("\n", "\r", "\r\n", "\v", "\f", "\u0085", "\u2028", "\u2029")))
case("offer-fmtp-and-extensions", *(row(sdp(["v=0"] + transport + audio + extras)) for extras in (
    ["a=fmtp:111 \t;foo=a=b;  2  ;=;empty=;\u200bquoted=1\u00a0", "a=fmtp:+111 ignored=1"],
    ["a=extmap:0 invalid", "a=extmap:256 invalid", "a=extmap:2/sendonly urn:directional"],
    ["a=extmap:+2   urn:plus", "a=extmap:2 urn:hello world", "a=extmap:5 urn:invalidé",
     "a=extmap:1 " + uri],
)))
case("offer-numeric-and-fingerprint-lexemes",
     row(offer.replace("111", "+111").replace("63", "063").replace("/48000/2", "/+048000/+02")),
     row(offer.replace("AA:AA", "+A:-0", 1)), row(offer.replace("AA:AA", "+A:-1", 1)),
     row(offer.replace("111 63", "111 18446744073709551616")), row(offer.replace("OpUs/", "opus//")))
for index, extras in enumerate((
    ["a=mid:other"], ["a=ice-ufrag:duplicate"], ["a=rtpmap:127 telephone-event/48000/2"],
    ["a=rtpmap:200 opus/48000/2"], ["a=rtpmap:111 opus/48000/2"],
    ["a=rtpmap:112 opus/48000/2"], ["a=extmap:1 invalid\0"],
    ["m=video 9 UDP/TLS/RTP/SAVPF 96"],
)):
    case(f"offer-scope-{index}", row(offer + sdp(extras)), row(offer + sdp(extras), control=True))
case("offer-bounded-input", row(offer + "x" * (99_999 - len(offer))), row(offer + "x" * (100_000 - len(offer))))
case("offer-bundle-transport", *(row(value, bundled=True, control=True) for value in (
    bundle + sdp(transport), bundle + "a=ice-ufrag:foreign\r\n",
    bundle.replace("a=group:BUNDLE audio data", "a=group:BUNDLE data audio"),
    bundle.replace("a=sctp-port:5000", "a=sctp-port:4999"),
    bundle.replace("a=mid:data", "a=mid:audio"),
    bundle.replace(transport[0] + "\r\n", "").replace(audio[0], audio[0] + "\r\n" + transport[0]),
    bundle.replace(audio[0], audio[0] + "\r\n" + transport[0]),
)))


def cert(role=2, algorithm="sha-256", fingerprint=digest):
    return part(1, part(1, part(1, algorithm) + part(2, fingerprint)) + num(2, role))


def stun(ufrag="remote", password="remotepassword1234567890"):
    return part(2, part(3, ufrag) + part(4, password))


def codec(payload=111, name="opus", kind=1, rate=48000, channels=2, extras=b""):
    return part(4, num(1, payload) + part(2, name) + num(3, kind) + num(4, rate)
                + num(5, channels) + extras)


def extension(identifier=1, name=uri, outbound=1, inbound=1):
    return part(5, num(1, identifier) + part(2, name) + num(3, outbound) + num(4, inbound))


def candidate(protocol=1, address="127.0.0.1", port=3478, priority=100, kind=1):
    return part(3, num(1, protocol) + part(2, address) + num(3, port) + num(4, priority) + num(5, kind))


base = cert() + stun()
negotiated = codec() + extension()
server = base + negotiated + candidate()
red_params = part(6, part(1) + part(2, "111/111"))
extra_codecs = codec(96, "VP8", 2, 90000, 1) + codec(63, "RED", extras=red_params)


def answers(name, *servers):
    case(name, *(row(offer, server) for server in servers),
         *(row(bundle, server, suite=3, bundled=True, control=True) for server in servers))


answers("answer-valid", server, cert(1) + stun("QQ==", "A" * 25 + "-_=") + negotiated + candidate(),
        base + extra_codecs + negotiated + candidate(2) + candidate(address="2001:db8::1", kind=4),
        base + candidate(kind=1) + candidate(kind=2) + candidate(kind=3) + candidate(kind=4) + negotiated,
        cert(2, "\ufeffsha-256", "\ufeff" + digest) + stun("\ufeffremote") + codec(name="\ufeffopus")
        + extension(name="\ufeff" + uri) + candidate(address="\ufeff127.0.0.1"))
answers("answer-error-precedence", b"", b"\x80", server + b"\x80", cert(3), cert(3) + server,
        cert(2, "sha-1") + stun(), cert() + stun("x") + part(4, b"\x80"),
        base + part(4, b"\x80") + part(5, b"\x80"), base + codec() + part(5, b"\x80") + part(3, b"\x80"))
answers("answer-codecs-and-formats", base + candidate() + codec(96), server + codec(),
        server + codec(111, "wrong"), server + codec(111, rate=1), server + codec(111, channels=1),
        base + candidate() + codec(extras=part(6, part(1, "x") + part(2, "1") + part(2, "2"))),
        base + candidate() + codec(extras=part(6, part(1, "x") + part(2, "a b"))),
        base + candidate() + codec(extras=part(6, part(1, "minptime") + part(2, "10")) + red_params))
answers("answer-extension-negotiation", server + extension(2), server + extension(0), server + extension(256),
        server + extension(1, "different"), server + extension(1, outbound=2),
        server + extension(1, inbound=2), server + extension(), server + part(5), server + num(5, 1))
answers("answer-candidate-validation", base + negotiated, base + negotiated + candidate(protocol=2),
        server + candidate(address="127.0.0.1\r\na=setup:active"), server + candidate(address="localhost"),
        server + candidate(port=65536), server + candidate(priority=1 << 32), server + candidate(kind=0),
        base + negotiated + part(3, b"\x80"), base + negotiated + num(3, 1) + candidate())
answers("answer-strict-credentials", *(cert() + stun(ufrag, password) + negotiated + candidate() for ufrag, password in (
    ("a+b/", "p" * 22), ("abcd", "a" * 256), ("abcd", "a" * 257), ("aa=a", "p" * 22),
    ("a-_+", "p" * 22), ("ab-_", "p" * 25 + "+_="), ("ab-_", "p" * 25 + "-_="), ("A===", "p" * 22),
)))

rng = random.Random(764)
fields = [cert(), stun(), codec(), extension(), candidate(2), candidate(), extra_codecs, num(100, 1)]
for index in range(12):
    rng.shuffle(fields)
    mixed = b"".join(fields)
    answers(f"answer-order-{index}", mixed, mixed + bytes([rng.randrange(0, 256)]))
