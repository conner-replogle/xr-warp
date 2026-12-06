// node test/model.test.js
const fs = require("fs"), path = require("path"), assert = require("assert")
const src = fs.readFileSync(path.join(__dirname, "..", "Model.js"), "utf8").replace(".pragma library", "")
const M = new Function(src + "; return { modelName, parseStatus, findGlasses, leasedGlasses, stateOf, running, uptime }")()

const s = M.parseStatus(JSON.stringify({ pid: 4242, phase: "running", host_render: true, held: null, fps: 59.6,
  screens: ["DP-7", "<img src=https://example.invalid/x>"], tint: 1, brightness: 6, error: "x".repeat(1000) }))
assert.strictEqual(s.pid, 4242)
assert.strictEqual(s.fps, 60)
assert.strictEqual(s.held, null)
assert.strictEqual(s.screens[1], "<img src=https://example.invalid/x>") // kept as text; every sink is PlainText
assert.ok(s.error.length <= 301)
assert.strictEqual(M.parseStatus("not json"), null)
assert.strictEqual(M.parseStatus(JSON.stringify({ pid: "1; rm -rf ~" })), null)
assert.strictEqual(M.parseStatus(JSON.stringify({ pid: 1 })), null)
assert.strictEqual(M.parseStatus(JSON.stringify({ pid: 12, phase: "evil" })).phase, "starting")

const mons = JSON.stringify([{ name: "DP-7", description: "Dell" }, { name: "DP-8", make: "Nreal", model: "XREAL 1S", description: "Nreal XREAL 1S", width: 1920, height: 1200, refreshRate: 60.0 }])
const g = M.findGlasses(mons)
assert.deepStrictEqual(g, { name: "DP-8", model: "XREAL 1S", mode: "1920x1200@60", disabled: false })
assert.strictEqual(M.findGlasses("[]"), null)

assert.strictEqual(M.stateOf(null, false, null), "off")
assert.strictEqual(M.stateOf(null, false, g), "ready")
assert.strictEqual(M.stateOf({ phase: "failed" }, false, g), "failed")
assert.strictEqual(M.stateOf({ phase: "failed" }, false, null), "off")
assert.strictEqual(M.stateOf({ phase: "starting" }, true, g), "starting")
assert.strictEqual(M.stateOf({ phase: "running", hostRender: true, held: null }, true, g), "holding")
assert.strictEqual(M.stateOf({ phase: "running", hostRender: true, held: false }, true, g), "adrift")
assert.strictEqual(M.stateOf({ phase: "running", hostRender: false }, true, g), "flat")
assert.strictEqual(M.stateOf({ phase: "running", hostRender: true }, false, g), "ready") // died without cleaning up
assert.ok(M.running("holding") && !M.running("ready"))
assert.strictEqual(M.uptime(100, 3_825_000), "1 h 2 min")
assert.strictEqual(M.parseStatus(JSON.stringify({ pid: 9, model: "Nreal XREAL 1S" })).model, "XREAL 1S")
assert.deepStrictEqual(M.leasedGlasses("DP-2\n"), { name: "DP-2", model: "XREAL glasses", mode: "leased", disabled: false })
assert.strictEqual(M.leasedGlasses("   "), null)
console.log("ok")
