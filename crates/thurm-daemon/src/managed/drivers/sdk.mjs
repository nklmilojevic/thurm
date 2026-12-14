// Host-installed SDKs only. No npm resolution in the pane's working directory.
import { createInterface } from "node:readline"
import { pathToFileURL } from "node:url"
import { randomBytes } from "node:crypto"
import { execFileSync } from "node:child_process"

const cli = process.env.THURM_SDK_CLI
const lines = createInterface({ input: process.stdin, terminal: false })
const controller = new AbortController()
let interrupt = () => controller.abort()
const send = (kind, text) => process.stdout.write(JSON.stringify({ kind, text }) + "\n")
const check = ok => { if (!ok) throw new Error("provider unavailable") }
let submit
const prompt = new Promise(resolve => { submit = resolve })

let decision
let serial = 0
function approve(tool, details) {
  const text = JSON.stringify({ tool, details })
  if (decision || Buffer.byteLength(text) > 4096) return false
  return new Promise(resolve => {
    const id = "sdk-" + ++serial
    decision = { id, resolve }
    process.stdout.write(JSON.stringify({ kind: "approval", text, decision_id: id }) + "\n")
  })
}

async function claude(sdk, input) {
  const tools = ["Read", "Edit", "Write"]
  const options = {
    pathToClaudeCodeExecutable: cli, cwd: input.cwd, abortController: controller,
    persistSession: input.persistent === true,
    settingSources: [], tools, strictMcpConfig: true, mcpServers: {},
    permissionMode: "default",
    settings: { disableAllHooks: true, permissions: {
      ask: tools, disableBypassPermissionsMode: "disable",
      blockReadsOutsideWorkingDirectories: true, blockWritesOutsideWorkingDirectories: true,
    } },
    canUseTool: async (name, args, context) => {
      if (tools.includes(name) && await approve(name, args) && !context.signal.aborted) {
        send("tool", name)
        return { behavior: "allow", updatedInput: args }
      }
      return { behavior: "deny", message: "Permission denied" }
    },
    includePartialMessages: true, maxTurns: 16,
    ...(input.native_id && { resume: input.native_id }),
    ...(input.model && { model: input.model }),
    ...(input.effort && { effort: input.effort }),
  }
  async function* messages() {
    yield { type: "user", message: { role: "user", content: await prompt }, parent_tool_use_id: null }
  }
  const query = sdk.query({ options, prompt: messages() })
  try {
    await query.initializationResult()
    send("ready")
    let streamed = false
    for await (const message of query) {
      if (message.type === "system" && message.subtype === "init") {
        check(message.cwd === input.cwd && !message.mcp_servers.length)
        send("native_id", message.session_id)
      } else if (message.type === "stream_event" && message.event.delta?.type === "text_delta") {
        if (message.event.delta.text) {
          send("delta", message.event.delta.text)
          streamed = true
        }
      } else if (message.type === "result") {
        check(message.subtype === "success" && !message.is_error)
        if (!streamed && message.result) send("assistant", message.result)
        send("usage", JSON.stringify(message.usage))
        return
      }
    }
    throw new Error("missing result")
  } finally { query.close() }
}

async function opencode(sdk, input) {
  // The SDK launches the server by name. Restrict PATH to the resolved CLI first.
  const password = randomBytes(32).toString("hex")
  if (input.persistent !== true) process.env.OPENCODE_DB = ":memory:"
  process.env.OPENCODE_SERVER_PASSWORD = password
  process.env.OPENCODE_SERVER_USERNAME = "opencode"
  process.env.OPENCODE_DISABLE_PROJECT_CONFIG = "1"
  process.env.OPENCODE_DISABLE_AUTOUPDATE = "1"
  process.env.PATH = cli.slice(0, cli.lastIndexOf("/")) + ":" + process.env.PATH
  const server = await sdk.createOpencodeServer({
    hostname: "127.0.0.1", port: 0, timeout: 20000, signal: controller.signal,
    config: { lsp: false, permission: "deny", share: "disabled", snapshot: false },
  })
  try {
    check(/^http:\/\/127\.0\.0\.1:\d+\/?$/.test(server.url))
    const client = sdk.createOpencodeClient({
      baseUrl: server.url, throwOnError: true,
      headers: { Authorization: "Basic " + Buffer.from("opencode:" + password).toString("base64") },
      fetch: request => fetch(request, { redirect: "error", signal: controller.signal }),
    })
    const directory = input.cwd
    const effective = await client.config.get({ directory })
    check(effective.data.lsp === false)
    // Built-in read/edit follow mutable symlinks after approval. Until the
    // server supports filesystem confinement, never grant either operation.
    const permission = [{ permission: "*", pattern: "*", action: "deny" }]
    const { data } = input.native_id
      ? await client.session.get({ directory, sessionID: input.native_id })
      : await client.session.create({ directory, permission })
    check(data.directory === directory && data.permission?.length === permission.length)
    check(permission.every((rule, i) => Object.keys(rule).every(k => rule[k] === data.permission[i][k])))
    check(!input.native_id || data.id === input.native_id)
    const sessionID = data.id
    interrupt = () => client.session.abort({ directory, sessionID }).finally(() => controller.abort())
    let model
    if (input.model) {
      const [providerID, modelID, extra] = input.model.split("/")
      check(providerID && modelID && !extra)
      model = { providerID, modelID }
    }
    send("ready")
    const text = await prompt
    send("native_id", sessionID)
    let finished = false
    const result = await Promise.race([
      client.session.prompt({ directory, sessionID, model, parts: [{ type: "text", text }] })
        .finally(() => { finished = true }),
      (async () => {
        while (!finished) {
          await new Promise(resolve => setTimeout(resolve, 300))
          if (finished) break
          const { data: requests } = await client.permission.list({ directory })
          for (const entry of requests) {
            if (entry.sessionID !== sessionID || finished) continue
            await client.permission.reply({ directory, requestID: entry.id, reply: "reject" })
            // Rejection invalidates the whole session's pending snapshot.
            break
          }
        }
        return new Promise(() => {})
      })(),
    ])
    check(!result.data.info.error)
    for (const part of result.data.parts) {
      if (part.type === "text" && part.text) send("assistant", part.text)
    }
    send("usage", JSON.stringify(result.data.info.tokens))
  } finally { server.close() }
}

async function start(input) {
  check(Number(process.versions.node.split(".")[0]) >= 22)
  const version = execFileSync(cli, ["--version"], { timeout: 5000, maxBuffer: 4096, encoding: "utf8" }).trim()
  const isClaude = input.provider === "claude"
  check(isClaude ? version.startsWith("2.1.346 ") : version === "1.19.6")
  const sdk = await import(pathToFileURL(process.env.THURM_SDK_MODULE))
  await (isClaude ? claude : opencode)(sdk, input)
  send("completed")
}

let started = false
lines.on("line", line => {
  const input = JSON.parse(line)
  if (!started) {
    started = true
    start(input).catch(() => send("error"))
  } else if (input.op === "interrupt") interrupt()
  else if (input.op === "respond") {
    check(decision && decision.id === input.decision_id)
    decision.resolve(input.answer === "allow_once")
    decision = undefined
  } else submit(input.text)
})
lines.on("close", () => controller.abort())
