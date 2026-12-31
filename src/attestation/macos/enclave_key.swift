// The Secure Enclave key of the device verification (#1465), for the
// background service (src/attestation/macos.rs). build.py compiles this to
// Contents/MacOS/enclave-key. It is a program of its own, so the app and the
// service don't depend on CryptoKit, which macOS has since 10.15.
//
//   enclave-key create   makes a key; prints its wrapped form and public key
//   enclave-key public   reads a wrapped key; prints its public key
//   enclave-key sign     reads a wrapped key and a message; prints r || s
//
// Everything goes in and out as lines of base64. The wrapped key works only in
// the Enclave that made it. No keychain is involved.

import CryptoKit
import Foundation
import Security

typealias EnclaveKey = SecureEnclave.P256.Signing.PrivateKey

struct Failure: Error, CustomStringConvertible {
    let description: String
}

func readData(_ what: String) throws -> Data {
    guard let line = readLine(), let data = Data(base64Encoded: line), !data.isEmpty else {
        throw Failure(description: "no \(what) on the standard input")
    }
    return data
}

func printData(_ data: Data) {
    print(data.base64EncodedString())
}

func makeKey() throws -> EnclaveKey {
    // On this Mac only, and only once somebody has signed in after a start.
    // Before that macOS answers errSecInteractionNotAllowed (-25308).
    guard let access = SecAccessControlCreateWithFlags(
        nil, kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly, .privateKeyUsage, nil
    ) else {
        throw Failure(description: "no access rules for the key")
    }
    return try EnclaveKey(accessControl: access)
}

func run(_ command: String?) throws {
    guard SecureEnclave.isAvailable else {
        throw Failure(description: "macOS says the Secure Enclave is not available")
    }
    switch command {
    case "create":
        let key = try makeKey()
        printData(key.dataRepresentation)
        printData(key.publicKey.x963Representation)
    case "public":
        let key = try EnclaveKey(dataRepresentation: readData("key"))
        printData(key.publicKey.x963Representation)
    case "sign":
        let key = try EnclaveKey(dataRepresentation: readData("key"))
        printData(try key.signature(for: readData("message")).rawRepresentation)
    default:
        throw Failure(description: "usage: enclave-key create|public|sign")
    }
}

do {
    try run(CommandLine.arguments.dropFirst().first)
} catch {
    let text = (error as? Failure)?.description ?? "\(error as NSError)"
    FileHandle.standardError.write(Data((text + "\n").utf8))
    exit(1)
}
