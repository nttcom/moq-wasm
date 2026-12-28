import Foundation

/// The NAL units of an Annex B access unit, without their start codes.
func annexBUnits(_ data: Data) -> [[UInt8]] {
    let bytes = [UInt8](data)
    var units: [[UInt8]] = []
    var index = 0
    var start: Int?
    while index + 3 <= bytes.count {
        if bytes[index] == 0, bytes[index + 1] == 0, bytes[index + 2] == 1 {
            if let unitStart = start, unitStart < index {
                units.append(Array(bytes[unitStart..<index]))
            }
            index += 3
            start = index
        } else if index + 4 <= bytes.count, bytes[index] == 0, bytes[index + 1] == 0,
            bytes[index + 2] == 0, bytes[index + 3] == 1
        {
            if let unitStart = start, unitStart < index {
                units.append(Array(bytes[unitStart..<index]))
            }
            index += 4
            start = index
        } else {
            index += 1
        }
    }
    if let unitStart = start, unitStart < bytes.count {
        units.append(Array(bytes[unitStart..<bytes.count]))
    }
    return units
}
