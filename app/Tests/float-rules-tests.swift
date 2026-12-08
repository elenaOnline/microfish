// Headless tests for LegacyFloatApps (the old whole-app float list Settings shows and removes). Temp files only.
import Foundation
do {
 var n = 0
 func ok(_ c: @autoclosure () -> Bool, _ m: String) { precondition(c(), "floatrules: " + m); n += 1 }
 let dir = FileManager.default.temporaryDirectory.appendingPathComponent("mf-floatrules-\(getpid())")
 try! FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
 defer { try? FileManager.default.removeItem(at: dir) }
 let file = dir.appendingPathComponent("floating-apps.json")

 ok(LegacyFloatApps.read(file).isEmpty, "a missing file lists nothing")
 ok(!LegacyFloatApps.remove("com.example.b", from: file), "nothing to remove from a missing file")
 ok(!FileManager.default.fileExists(atPath: file.path), "and removing does not create it")

 try! #"["com.example.b","com.example.a","","com.example.a"]"#.write(to: file, atomically: true, encoding: .utf8)
 ok(LegacyFloatApps.read(file) == ["com.example.a", "com.example.b"], "entries are listed sorted, deduplicated, without blanks")

 ok(LegacyFloatApps.remove("com.example.a", from: file), "removal reports success")
 ok(LegacyFloatApps.read(file) == ["com.example.b"], "only that entry is gone")
 ok(!LegacyFloatApps.remove("com.example.a", from: file), "removing it again does nothing")
 ok(LegacyFloatApps.remove("com.example.b", from: file), "the last entry goes too")
 ok(try! String(contentsOf: file, encoding: .utf8) == "[]", "leaving the empty list the engine reads as no apps")

 try! "not json".write(to: file, atomically: true, encoding: .utf8)
 ok(LegacyFloatApps.read(file).isEmpty, "garbage lists nothing")
 ok(!LegacyFloatApps.remove("x", from: file), "and is left alone")
 ok(try! String(contentsOf: file, encoding: .utf8) == "not json", "untouched")

 print("floatrules: \(n) checks passed")
}
