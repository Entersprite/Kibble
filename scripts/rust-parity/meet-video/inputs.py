import json
import random


def varint(value):
    encoded = bytearray()
    while value >= 128:
        encoded.append(value & 127 | 128)
        value >>= 7
    return bytes(encoded) + bytes([value])


def num(field, value):
    return varint(field << 3) + varint(value)


def part(field, value=b""):
    if isinstance(value, str):
        value = value.encode()
    return varint(field << 3 | 2) + varint(len(value)) + value


def row(sdp, server=None, sources="", suite=3):
    output = [str(suite), sdp.encode().hex()]
    if server is not None:
        output += [server.hex(), sources]
    return " ".join(output) + "\n"


def case(name, *rows):
    print(json.dumps({"name": name, "stdin": "".join(rows)}))


digest = ":".join(["AA"] * 32)
extension_name = "urn:ietf:params:rtp-hdrext:toffset"
transport = ["a=ice-ufrag:test", "a=ice-pwd:syntheticpassword12345678",
             "a=fingerprint:sha-256 " + digest, "a=setup:actpass"]
session = ["v=0", "o=- 1 1 IN IP4 127.0.0.1", "s=-", "t=0 0"]
audio = ["m=audio 9 UDP/TLS/RTP/SAVPF 111", "a=mid:audio", "a=sendrecv", "a=rtcp-mux",
         "a=rtpmap:111 opus/48000/2", "a=extmap:1 " + extension_name, "a=msid:local audio",
         "a=ssrc:1001 cname:local", "a=ssrc:1001 msid:local audio"]
codecs = ["a=rtpmap:96 VP8/90000", "a=rtpmap:97 RTX/90000", "a=fmtp:97 apt=96"]
feedback = ["a=rtcp-fb:96 nack", "a=rtcp-fb:96 nack pli", "a=rtcp-fb:96 ccm fir", "a=extmap:7 " + extension_name]
camera = ["m=video 9 UDP/TLS/RTP/SAVPF 96 97", "a=mid:camera", "a=sendrecv", "a=rtcp-mux"] + codecs + feedback + [
    "a=ssrc:2001 cname:local", "a=ssrc:2002 cname:local", "a=ssrc-group:FID 2001 2002"]
receive = ["m=video 9 UDP/TLS/RTP/SAVPF 96 97", "a=mid:recv", "a=recvonly", "a=rtcp-mux"] + codecs + feedback
app = ["m=application 9 UDP/DTLS/SCTP webrtc-datachannel", "a=mid:data", "a=sctp-port:5000"]
all_sections = [audio, camera, receive, app]


def offer(sections=None, mids=None, separator="\r\n", inherited=True):
    sections = all_sections if sections is None else sections
    if mids is None:
        mids = [line.split(":", 1)[1] for section in sections for line in section if line.startswith("a=mid:")]
    lines = session + ["a=group:BUNDLE " + " ".join(mids)]
    if inherited:
        lines += transport
    for section in sections:
        lines += section
        if not inherited:
            lines += transport
    return separator.join(lines) + separator


base = offer()
second = [line if line != "a=mid:recv" else "a=mid:recv2" for line in receive]
multi = offer([audio, camera, receive, second, app])
early_sctp = offer([audio, app, camera, receive])
without_rtx = offer([audio, *[
    [line.replace("96 97", "96") for line in section if not line.startswith(("a=rtpmap:97", "a=fmtp:97"))]
    for section in (camera, receive)], app])

case("offer-transport-and-order", *(row(value, suite=suite)
     for value in (base, offer(inherited=False), early_sctp, multi, without_rtx)
     for suite in (1, 2, 3)))
case("offer-receiver-bounds", row(offer([audio, camera, app])), *(row(offer(
    [audio, camera, *[[line.replace("a=mid:recv", f"a=mid:recv{n}") for line in receive]
                      for n in range(count)], app])) for count in (7, 8, 9)))
case("offer-line-endings", *(row(offer(separator=ending)) for ending in (
    "\n", "\r", "\r\n", "\u0085", "\u2028", "\u2029")))
for name, values in (
    ("layout", [
        base.replace("a=mid:recv", "a=mid:camera"),
        offer(mids=["audio", "recv", "camera", "data"]),
        offer([camera, audio, receive, app]),
        base.replace("m=application", "m=unrecognized"),
        base.replace("a=sctp-port:5000", "a=sctp-port:6000"),
        base + "m=video unknown\r\n",
    ]),
    ("transport", [
        base.replace("a=mid:recv", "a=mid:recv\r\na=ice-ufrag:wrong"),
        base.replace("a=mid:camera", "a=mid:camera\r\na=ice-ufrag:test"),
        base.replace("a=mid:camera", "a=mid:camera\r\na=setup:active"),
        base.replace("a=mid:recv", "a=mid:recv\r\na=ice-ufrag:test\r\na=ice-ufrag:test"),
    ]),
    ("codecs", [
        base.replace("VP8/90000", "H264/90000"),
        base.replace("RTX/90000", "RTX/+90000"),
        base.replace("a=rtpmap:96", "a=rtpmap:+96"),
        base.replace("a=fmtp:97 apt=96", "a=fmtp:97 apt=+96"),
        base.replace("a=fmtp:97 apt=96", "a=fmtp:97 apt=98"),
        base.replace("SAVPF 96 97", "SAVPF 96 97 101"),
        base.replace("VP8/90000", "vp8/90000", 1),
        base.replace("RTX/90000", "RTX/90000\r\na=rtpmap:97 RTX/90000"),
    ]),
    ("sender", [
        base.replace("a=ssrc-group:FID", "a=ssrc-group:SIM"),
        base.replace("FID 2001 2002", "FID 2002 2001"),
        base.replace("FID 2001 2002", "FID 2001 2001"),
        base.replace("a=ssrc:2002", "a=ssrc:2003"),
        base.replace("a=ssrc:2002 cname:local\r\na=ssrc-group:FID 2001 2002\r\n", ""),
        base.replace("a=recvonly", "a=sendrecv"),
        base.replace("a=mid:recv", "a=mid:recv\r\na=ssrc:2003 cname:unexpected"),
    ]),
):
    case("offer-" + name, *(row(value) for value in values))


def codec(field, payload, name, kind, rate, channels, extras=b""):
    return part(field, num(1, payload) + part(2, name) + num(3, kind) + num(4, rate) + num(5, channels) + extras)


def extension(id, name, media):
    return part(5, num(1, id) + part(2, name) + num(3, media) + num(4, 1))


def apt(value):
    return part(6, part(1, "apt") + part(2, value))


cert = part(1, part(1, part(1, "sha-256") + part(2, digest)) + num(2, 2))
stun = part(2, part(3, "remote") + part(4, "remotepassword1234567890"))
ice = part(3, num(1, 1) + part(2, "127.0.0.1") + num(3, 3478) + num(4, 100) + num(5, 1))
opus = codec(4, 111, "OpUS", 1, 48000, 2)
vp8 = codec(4, 96, "vp8", 2, 90000, 1)
rtx = codec(4, 97, "rtx", 2, 90000, 1, apt("96"))
audio_server = cert + stun + ice + opus + extension(1, extension_name, 1)
server = audio_server + vp8 + rtx + extension(7, extension_name, 2)

case("answer-slot-order", *(row(value, server, sources)
     for value in (base, multi, early_sctp)
     for sources in ("", "-", "3001/3002", "3001,-", "3001,4001/4002", "-,4001", "-,-,-",
                     "3001,3001", "3001/3002,3002/4002")))
case("answer-presentation-audio", *(
    row(offer([[line.replace("a=sendrecv", direction) for line in audio], camera, receive, app]), server)
    for direction in ("a=recvonly", "a=inactive", "a=sendrecv")))
case("answer-codec-selection", *(row(base, value) for value in (
    audio_server + rtx + vp8, audio_server, audio_server + rtx, audio_server + vp8, server + vp8,
    audio_server + vp8 + codec(4, 97, "rtx", 2, 90000, 1, apt("98")),
    audio_server + vp8 + codec(4, 97, "rtx", 2, 90000, 1, apt("096")),
    audio_server + codec(4, 96, "vp8", 2, 90000, 1, num(7, 1)),
    audio_server + codec(4, 96, "vp8", 2, 90000, 1, num(7, 0)),
    audio_server + codec(4, 96, "vp8", 2, 90000, 1, apt("96")),
)))
case("answer-per-section-extensions-and-feedback",
     row(offer([audio, camera, [line for line in receive if not line.startswith("a=extmap:")], app]), server),
     row(base, server + extension(7, extension_name, 2)), row(base, server + extension(8, extension_name, 2)),
     row(base, server + extension(0, extension_name, 2)), row(base, server + extension(7, "unsafe uri", 2)))
case("answer-audio-error-precedence", *(row(base, value) for value in (
    b"\x80", stun + ice + opus + rtx, cert + ice + opus, cert + stun + opus + vp8 + rtx,
    cert + stun + ice + vp8 + rtx, audio_server + part(4, b"\x80"),
    audio_server + part(5, b"\x80") + vp8, audio_server + part(3, b"\x80") + rtx,
)))

rng = random.Random(765)
fields = [cert, stun, ice, opus, vp8, rtx, extension(7, extension_name, 2)]
for index in range(12):
    rng.shuffle(fields)
    case(f"answer-server-order-{index}", row(multi, b"".join(fields), "3001/3002,4001/4002"))
