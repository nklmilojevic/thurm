// Run with node --test sdk.test.mjs. Exercise the embedded bridge exactly as
// the daemon loads it, with a synthetic SDK and no provider account.
import { test } from "node:test"
import assert from "node:assert/strict"
import { spawnSync } from "node:child_process"
import { mkdtempSync, readFileSync, rmSync, symlinkSync, mkdirSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"

const bridge = readFileSync(new URL("./sdk.mjs", import.meta.url), "utf8")
const safe = { lsp:false, snapshot:false }
function fixture(effective, resume = false, name = "workspace") {
  const root = mkdtempSync(join(tmpdir(), "thurm-sdk-"))
  try {
    const cwd = join(root, name)
    mkdirSync(cwd)
    const profile = join(root, "profile")
    mkdirSync(profile)
    writeFileSync(join(root, "outside"), "private")
    symlinkSync(join(root, "outside"), join(cwd, "link"))
    const script = `
      import assert from "node:assert/strict"
      const cwd = process.cwd()
      let finish
      let rejected = false
      const sdk = {
        async createOpencodeServer({ config }) {
          console.log("launch")
          const env = process.env
          assert.equal(env.HOME, env.THURM_MANAGED_OPENCODE_HOME)
          assert.equal(env.XDG_DATA_HOME, ${resume} ? env.TMPDIR + "/.local/share/thurm/managed" : env.HOME + "/data")
          assert.equal(env.XDG_CONFIG_HOME, env.HOME + "/config")
          assert.equal(env.OPENCODE_PURE, "1")
          assert.equal(env.OPENCODE_DISABLE_PROJECT_CONFIG, "1")
          for (const key of ["CONFIG", "CONFIG_DIR", "CONFIG_CONTENT", "TEST_HOME", "AUTH_CONTENT", "PERMISSION"]) {
            assert.equal(env["OPENCODE_" + key], undefined)
          }
          assert.equal(env.ANTHROPIC_API_KEY, "synthetic")
          assert.equal(env.OPENCODE_DB, ${resume} ? undefined : ":memory:")
          assert.equal(config.snapshot, false)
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
              async get({ directory, sessionID }) {
                console.log("resume")
                assert.equal(sessionID, "s")
                return { data: { id:"s", directory, permission:[{permission:"*",pattern:"*",action:"deny"}] } }
              },
              async create({ directory, permission }) {
                console.log("create")
                assert.deepEqual(permission, [{ permission:"*", pattern:"*", action:"deny" }])
                return { data: { id:"s", directory, permission } }
              },
              prompt({ model }) {
                assert.deepEqual(model, {providerID:"edenai", modelID:"anthropic/claude-sonnet-5"})
                return new Promise(resolve => { finish = resolve })
              },
            },
            permission: {
              async list() {
                if (rejected) {
                  finish({data:{info:{tokens:{}},parts:[{type:"text",text:"one"}, {type:"text",text:"two"}]}})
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
      await opencode({ cwd, model:"edenai/anthropic/claude-sonnet-5",
        persistent:${resume}, native_id:${resume} ? "s" : undefined }, () => {
          assert.equal(process.env.OPENCODE_PURE, "1")
          assert.equal(process.env.OPENCODE_CONFIG_DIR, undefined)
          return sdk
        })
      assert.ok(rejected)
      console.log("done")
    `
    return spawnSync(process.execPath, ["--input-type=module", "-e", bridge + script], {
      cwd, encoding:"utf8", timeout:5000, env: {
        THURM_MANAGED_OPENCODE_HOME:profile,
        THURM_SDK_CLI: "/bin/opencode", HOME:root, TMPDIR:root, XDG_CONFIG_HOME:root,
        OPENCODE_TEST_HOME:root, OPENCODE_CONFIG_DIR:root, OPENCODE_CONFIG:root,
        OPENCODE_CONFIG_CONTENT:"{}", OPENCODE_AUTH_CONTENT:"{}", OPENCODE_PERMISSION:"{}",
        OPENCODE_DB:"unexpected", ANTHROPIC_API_KEY:"synthetic",
      },
    })
  } finally { rmSync(root, { recursive: true, force: true }) }
}

test("OpenCode requires the daemon-owned profile before loading the SDK", () => {
  const result = spawnSync(process.execPath, ["--input-type=module", "-e", bridge + `
    await opencode({ cwd:process.cwd() }, () => console.log("loaded"))
  `], { encoding:"utf8", timeout:5000, env:{ HOME:tmpdir() } })
  assert.equal(result.status, 1)
  assert.match(result.stderr, /provider unavailable/)
  assert.equal(result.stdout, "")
})

test("OpenCode refuses ambiguous directories before launch", () => {
  const result = fixture(safe, false, "literal%2Fescape")
  assert.equal(result.status, 1)
  assert.match(result.stderr, /provider unavailable/)
  assert.equal(result.stdout, "")
})

test("OpenCode rejects unsafe effective config before creating or resuming", () => {
  for (const override of [
    { lsp:undefined }, { lsp:true }, { lsp:{ biome:{} } },
    { snapshot:true }, { snapshot:undefined },
    { mcp:{ local:{ enabled:true } } }, { mcp:{ remote:{} } }, { mcp:null },
  ]) {
    for (const resume of [false, true]) {
      const result = fixture({ ...safe, ...override }, resume)
      assert.equal(result.status, 1, result.stderr)
      assert.match(result.stderr, /provider unavailable/)
      assert.equal(result.stdout, "launch\n")
    }
  }
})

function items(result) {
  return result.stdout.split("\n").filter(line => line.startsWith("{")).map(line => JSON.parse(line))
    .filter(event => ["delta", "assistant"].includes(event.kind))
    .map(({kind, text, data}) => [kind, text, data.item_id])
}

test("OpenCode isolates config, preserves model paths and refreshes denied requests", () => {
  for (const resume of [false, true]) {
    const result = fixture({ ...safe, mcp:{ local:{ enabled:false } } }, resume)
    assert.equal(result.status, 0, result.stderr)
    assert.doesNotMatch(result.stdout, /approval|tool/)
    assert.match(result.stdout, /done/)
    assert.deepEqual(items(result), [["assistant","one","sdk-1"], ["assistant","two","sdk-2"]])
  }
})

test("Claude honors persistence and groups deltas by message", () => {
  const script = `
    import assert from "node:assert/strict"
    for (const persistent of [false, true]) {
      const sdk = {
        query({ options }) {
          assert.equal(options.persistSession, persistent)
          return {
            async initializationResult() {},
            async *[Symbol.asyncIterator]() {
              if (persistent) {
                for (const texts of [["a","b"], ["c"]]) {
                  yield {type:"stream_event", event:{ type:"message_start" }}
                  for (const text of texts) {
                    yield {type:"stream_event", event:{ type:"content_block_delta", delta:{ type:"text_delta", text } }}
                  }
                }
              }
              yield {type:"result", subtype:"success", usage:{}, result:"fallback"}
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
  assert.deepEqual(items(result), [
    ["assistant","fallback","sdk-1"], ["delta","a","sdk-1"], ["delta","b","sdk-1"], ["delta","c","sdk-2"],
  ])
})
