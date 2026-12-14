// Run with node --test sdk.test.mjs. Exercise the embedded bridge exactly as
// the daemon loads it, with a synthetic SDK and no provider account.
import { test } from "node:test"
import assert from "node:assert/strict"
import { spawnSync } from "node:child_process"
import { mkdtempSync, readFileSync, rmSync, symlinkSync, mkdirSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"

const bridge = readFileSync(new URL("./sdk.mjs", import.meta.url), "utf8")
function fixture(effective) {
  const root = mkdtempSync(join(tmpdir(), "thurm-sdk-"))
  try {
    const cwd = join(root, "workspace")
    mkdirSync(cwd)
    writeFileSync(join(root, "outside"), "private")
    symlinkSync(join(root, "outside"), join(cwd, "link"))
    const script = `
      import assert from "node:assert/strict"
      const cwd = process.cwd()
      let finish
      let rejected = false
      const sdk = {
        async createOpencodeServer({ config }) {
          assert.equal(process.env.OPENCODE_DB, ":memory:")
          assert.equal(config.lsp, false)
          return { url: "http://127.0.0.1:1234", close() {} }
        },
        createOpencodeClient() {
          return {
            config: { async get({ directory }) {
              assert.equal(directory, cwd)
              return { data: ${JSON.stringify(effective)} }
            } },
            session: {
              async create({ directory, permission }) {
                assert.deepEqual(permission, [{ permission:"*", pattern:"*", action:"deny" }])
                return { data: { id:"s", directory, permission } }
              },
              prompt() { return new Promise(resolve => { finish = resolve }) },
            },
            permission: {
              async list() {
                if (rejected) {
                  finish({data:{info:{tokens:{}},parts:[]}})
                  return { data: [] }
                }
                return { data: [
                  { sessionID:"s", id:"a", permission:"read", patterns:[cwd + "/link"] },
                  { sessionID:"s", id:"b", permission:"edit", patterns:[cwd + "/new"] },
                ] }
              },
              async reply({requestID, reply}) {
                assert.equal(requestID, "a")
                assert.equal(reply, "reject")
                rejected = true
              },
            },
          }
        },
      }
      submit("synthetic")
      await opencode(sdk, { cwd })
      assert.ok(rejected)
      console.log("done")
    `
    return spawnSync(process.execPath, ["--input-type=module", "-e", bridge + script], {
      cwd, encoding:"utf8", timeout:5000, env: { THURM_SDK_CLI: "/bin/opencode" },
    })
  } finally { rmSync(root, { recursive: true, force: true }) }
}

test("OpenCode refuses missing or enabled LSP before ready", () => {
  for (const config of [{}, { lsp:true }, { lsp:{ biome:{} } }]) {
    const result = fixture(config)
    assert.equal(result.status, 1)
    assert.match(result.stderr, /provider unavailable/)
    assert.equal(result.stdout, "")
  }
})
test("OpenCode rejects symlink access without approval and refreshes after rejection", () => {
  const result = fixture({ lsp:false })
  assert.equal(result.status, 0, result.stderr)
  assert.doesNotMatch(result.stdout, /approval|tool/)
  assert.match(result.stdout, /done/)
})

test("Claude uses the host session storage policy", () => {
  const script = `
    import assert from "node:assert/strict"
    for (const persistent of [false, true]) {
      const sdk = {
        query({ options }) {
          assert.equal(options.persistSession, persistent)
          return {
            async initializationResult() {},
            async *[Symbol.asyncIterator]() {
              yield {type:"result", subtype:"success", usage:{}}
            },
            close() {},
          }
        },
      }
      await claude(sdk, { cwd:process.cwd(), persistent })
    }
  `
  const result = spawnSync(process.execPath, ["--input-type=module", "-e", bridge + script], {
    encoding:"utf8", timeout:5000, env: { THURM_SDK_CLI: "/bin/claude" },
  })
  assert.equal(result.status, 0, result.stderr)
})
