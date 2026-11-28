import Foundation

extension MeetAudioOffer {
    static func atom(_ value: String) -> Bool {
        !value.isEmpty && value.utf8.count <= 512 && value.utf8.allSatisfy { (33 ... 126).contains($0) }
    }
}
