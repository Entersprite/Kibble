#!/usr/bin/env bash
# Replay synthetic provider cases against the Swift APIs linked with Rust.
set -euo pipefail
cd "$(dirname "$0")/../.."

if ! command -v rust-anything >/dev/null; then
    echo 'Install the parity runner with npm install -g rust-anything@5.0.1.' >&2
    exit 1
fi

./scripts/build-rust-core.sh
workspace=$(mktemp -d "${TMPDIR:-/tmp}/kibble-parity.XXXXXXXX")
trap 'rm -rf "$workspace"' EXIT
artifacts=Packages/GChatBridgeCore/Artifacts
if [[ "$(uname -s)" == Darwin ]]; then
    archive=$(find "$artifacts/KibbleCoreFFI.xcframework" -path '*/macos-*/*.a' -print -quit)
    headers="$(dirname "$archive")/Headers"
else
    archive="$artifacts/native/libKibbleCoreFFI.a"
    headers=Packages/KibbleCore/include/provider
fi

replay() {
    local unit="$1"
    shift
    local directory="$workspace/$unit" fixture="scripts/rust-parity/$unit"
    local source original originals=()
    mkdir "$directory"
    for source in "$@"; do
        original="$directory/Original-${source##*/}"
        git show "a9c7cba3:$source" > "$original"
        originals+=("$original")
    done
    if [[ "$unit" == channel ]]; then
        # The standalone JSON value references this error enum, while the
        # remainder of its declaring file depends on SwiftProtobuf.
        local encoder="$provider/Wire/PBLiteEncoder.swift"
        git show "a9c7cba3:$encoder" | sed -n '/^public enum PBLiteError:/,/^}/p' > "$directory/Original-PBLiteError.swift"
        sed -n '/^public enum PBLiteError:/,/^}/p' "$encoder" > "$directory/Candidate-PBLiteError.swift"
        originals+=("$directory/Original-PBLiteError.swift")
        set -- "$@" "$directory/Candidate-PBLiteError.swift"
    fi
    if [[ "$unit" == meet-data || "$unit" == meet-media || "$unit" == meet-rtc || "$unit" == meet-video || "$unit" == meet-streams ]]; then
        local support="scripts/rust-parity/meet-data/Support.swift"
        originals+=("$support")
        set -- "$@" "$support" "$provider/API/MeetDataBridge.swift"
    fi
    if [[ "$unit" == meet-activities ]]; then
        local confirmation=Packages/LocalBridgeBackend/Sources/LocalBridgeBackend/NativeMeetCallSession+ActivityConfirmation.swift
        {
            printf 'import Foundation\nextension NativeMeetCallSession {\n'
            git show "a9c7cba3:$confirmation" | sed -n '/^    func confirmActivity(_ activity:/,$p'
        } > "$directory/Original-ActivityConfirmation.swift"
        {
            printf 'import Foundation\nextension NativeMeetCallSession {\n'
            sed -n '/^    func confirmActivity(_ activity:/,$p' "$confirmation"
        } > "$directory/Candidate-ActivityConfirmation.swift"
        originals+=("$fixture/Support.swift" "$directory/Original-ActivityConfirmation.swift")
        set -- "$@" "$fixture/Support.swift" "$directory/Candidate-ActivityConfirmation.swift" \
            "$provider/API/MeetDataBridge.swift" "$provider/API/MeetActivityObservations.swift"
    fi
    if [[ "$unit" == meet-host-policy ]]; then
        originals+=("$fixture/Support.swift")
        set -- "$@" "$fixture/Support.swift" "$provider/API/MeetDataBridge.swift" \
            "$provider/API/MeetActivityWire+Settings.swift" "$provider/API/MeetActivityCommand.swift" \
            "$provider/API/MeetHostPolicy.swift"
    fi
    python3 "$fixture/inputs.py" > "$directory/inputs.jsonl"
    if [[ "$unit" == meet-host-policy ]]; then
        swiftc -D KIBBLE_HOST_REFERENCE "${originals[@]}" "$fixture/main.swift" -o "$directory/swift-original"
    else
        swiftc "${originals[@]}" "$fixture/main.swift" -o "$directory/swift-original"
    fi
    swiftc -I "$headers" "$archive" "$@" "$fixture/main.swift" -o "$directory/swift-rust"

    printf 'Rust Anything parity for %s\n' "$unit"
    rust-anything app record --no-traps --inputs "$directory/inputs.jsonl" "$directory" -- ./swift-original
    rust-anything app replay "$directory"
    rust-anything app replay --build ./swift-rust "$directory"
}

provider=Packages/GChatBridgeCore/Sources/GChatBridgeCore
replay api "$provider/API/APIRequests.swift" "$provider/API/APIResponseBody.swift" \
    "$provider/Session/ChatEndpoints.swift" "$provider/Session/QueryEncoding.swift" \
    "$provider/Transport/HTTPTransport.swift" "$provider/Transport/HTTPHeaders.swift" \
    "$provider/Transport/HTTPBodyTooLarge.swift"
replay webchannel "$provider/Session/ChunkParser.swift"
replay protobuf "$provider/API/ProtoFieldScan.swift"
replay channel "$provider/Session/ChannelReducer.swift" "$provider/Session/ChannelFailure.swift" \
    "$provider/Session/ChannelChunk.swift" "$provider/Session/ChunkParser.swift" \
    "$provider/Wire/PBLiteValue.swift" "$provider/Transport/TransportFailureReason.swift"
replay meet-data "$provider/API/ProtoFieldScan.swift" "$provider/API/MeetProto.swift" \
    "$provider/API/MeetActivityDataWire.swift" "$provider/API/MeetCaptionWire.swift"
replay meet-media "$provider/API/ProtoFieldScan.swift" "$provider/API/MeetProto.swift" \
    "$provider/API/MeetMediaSessionWire.swift" "$provider/API/MeetMediaSessionWire+Channels.swift" \
    "$provider/API/MeetAudioStreamWire.swift"
replay meet-rtc "$provider/API/ProtoFieldScan.swift" "$provider/API/MeetProto.swift" \
    "$provider/API/MeetAudioOffer.swift" "$provider/API/MeetAudioOffer+MediaSections.swift" \
    "$provider/API/MeetAudioAnswer.swift"
replay meet-video "$provider/API/ProtoFieldScan.swift" "$provider/API/MeetProto.swift" \
    "$provider/API/MeetAudioOffer.swift" "$provider/API/MeetAudioOffer+MediaSections.swift" \
    "$provider/API/MeetAudioAnswer.swift" "$provider/API/MeetVideoOffer.swift" \
    "$provider/API/MeetVideoAnswer.swift" "$provider/API/MeetVideoSource.swift"
replay meet-streams "$provider/API/ProtoFieldScan.swift" "$provider/API/MeetProto.swift" \
    "$provider/API/MeetAudioOffer.swift" "$provider/API/MeetAudioOffer+MediaSections.swift" \
    "$provider/API/MeetVideoSource.swift" "$provider/API/MeetVideoStreamWire.swift"
replay meet-activities "$provider/API/ProtoFieldScan.swift" "$provider/API/MeetProto.swift" \
    "$provider/API/MeetActivityCollections.swift"
replay meet-host-policy "$provider/API/ProtoFieldScan.swift" "$provider/API/MeetProto.swift" \
    "$provider/API/MeetActivityWire.swift" "$provider/API/MeetActivityWire+Access.swift"
