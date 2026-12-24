// The owner's words in the operator's session, for the thread of their day (hgl-ai#3978).
// It hands over what one key each brought into the input box, and says where something else
// stood. All the rest, the day's thread, the secrets, a hub that is away, is the command's
// (`hgl-ai thread record`). What it knows of a message is in memory only.
// The other way, each message of the owner brings the session what the chat decided and
// changed since the last one (hgl-ai#3979), which is `hgl-ai thread since`.

const MARK = '[pasted text, left out]'
// How the program shows a long paste: in the box, and in the message that is sent.
const CHIP = /\s*\[Pasted text #\d+[^\]]*\]\s*/g
const PASTE = /\s*<pasted_content id="([0-9a-f]+)">\n[\s\S]*?\n<\/pasted_content id="\1">\s*/g
// Messages of the owner. Every other origin is a program's or another session's.
const OWNER = ['composer', 'bridge', 'sdk', 'slack-ping']
// The longest that the program lets a command run. The wait for the hub is the command's own
// setting, `answer_wait_seconds`.
const LONGEST_MS = 600000

const flat = (text, without) => text.replace(without, '').replace(/\s+/g, '')
const none = n => new Array(n).fill(false)
const empty = () => ({ text: '', by: [] })

/** The words of `box` that were typed, with the mark in place of each other part. */
export function typed({ text, by }) {
  let words = '', left = false
  for (let i = 0; i < text.length; ) {
    let end = i
    while (end < text.length && !!by[end] === !!by[i]) end++
    const part = text.slice(i, end)
    const keep = by[i] || !part.trim()
    left ||= !keep
    words += keep ? part : MARK
    i = end
  }
  const some = !!words.replaceAll(MARK, '').trim()
  return { words: some ? words.trim() : '', left, kind: left ? (some ? 'part' : 'out') : 'whole' }
}

/** The options that `answer` names, and the mark for words that are none of them. */
export function chosen(answer, options) {
  const labels = options.map(o => o.label).sort((a, b) => b.length - a.length)
  const taken = []
  let rest = answer.trim()
  while (rest) {
    const label = labels.find(l => rest === l || rest.startsWith(`${l}, `))
    if (label === undefined) return { words: [...taken, MARK].join(', '), left: true }
    taken.push(label)
    rest = rest.slice(label.length + 2)
  }
  return { words: taken.join(', '), left: false }
}

function today() {
  const now = new Date(), two = n => String(n).padStart(2, '0')
  return `${now.getFullYear()}-${two(now.getMonth() + 1)}-${two(now.getDate())}`
}

// What stands here is of this session, and goes with it.
let command, steps, isOn = false
// The box: its text, and for each character whether one key brought it. `sent` is the box
// that a submit has just emptied, `seen` the texts that an undo can bring back.
let box = empty(), sent = box, seen = new Map()
const count = { whole: 0, part: 0, out: 0 }
let last
// The owner's messages that began no turn yet, and the turns that one began.
let asked = []
const turns = new Set()
// What the command does not have yet, and the last failure.
let waiting = [], failed = ''
// What the last list of the chat gave, for the next one, and the call that runs. How long a
// message waits for it, the pause after a failure and its end, and that failure.
let given, asking, listMs, pauseMs, pausedTo = 0, missed = ''

function put(text, by) {
  box = { text, by: by.length === text.length ? by : none(text.length) }
  if (seen.size < steps) seen.set(text, box.by)
}

const reason = ran => ran.stderr.trim().split('\n').pop() || `${command} ended with ${ran.exitCode}`

/** Give `item` to the command, which keeps it before it sends it. */
async function hand($, item) {
  const { of, words, left, day, id } = item
  const argv = [command, 'thread', 'record', '--json', '--of', of, '--day', day, '--id', id, '--body-file', '-']
  if (left) argv.push('--left-out')
  let why = '', kept = false
  try {
    const ran = await $.process.run(argv, { stdin: words, timeoutMs: LONGEST_MS })
    kept = ran.exitCode === 0
    if (!kept) {
      why = reason(ran)
      try { kept = JSON.parse(ran.stdout).kept === true } catch {}
    }
  } catch (e) {
    why = `${command} did not run: ${e?.message ?? e}`
  }
  item.running = undefined
  if (kept) waiting = waiting.filter(w => w !== item)
  // One line for a failure, and not again for each message that has the same.
  if (why && why !== failed) $.ui.log(`terminal words: ${why.slice(0, 500)}`)
  failed = why
}

/** The session never waits for it. What did not go before goes again, under its id. */
function record($, of, { words, left }) {
  if (!isOn) return
  waiting.push({ of, words, left, day: today(), id: crypto.randomUUID() })
  for (const item of waiting) item.running ??= hand($, item)
}

/** What the model reads of the chat, if anything, and what the next list goes on from. */
async function list($) {
  // No message waits again so soon for a hub that did not answer.
  if (Date.now() < pausedTo) return {}
  let why
  try {
    const argv = [command, 'thread', 'since', '--json', ...(given ? ['--after-file', '-'] : [])]
    const stdin = given ? { stdin: JSON.stringify(given) } : {}
    const ran = await $.process.run(argv, { ...stdin, timeoutMs: listMs })
    if (ran.exitCode === 0) {
      const { from, lines, rest, next } = JSON.parse(ran.stdout)
      missed = ''
      if (!lines.length) return { next }
      const head = `The owner's chat since ${from}, from the threads' record (UTC). It is no message of the owner to you:`
      return { next, text: [head, ...lines, ...(rest ? [rest] : [])].join('\n') }
    }
    why = reason(ran)
  } catch (e) {
    why = `${command} did not run: ${e?.message ?? e}`
  }
  pausedTo = Date.now() + pauseMs
  // One line, and not again with each message. `given` stays, so the next list has it all.
  if (why === missed) return {}
  missed = why
  const text = `What the chat decided and changed is not known: ${why.slice(0, 500)}`
  $.ui.log(text)
  return { text }
}

/** [`list`], once at a time: a message that comes meanwhile waits, and goes without. */
async function news($) {
  if (asking) {
    await asking
    return {}
  }
  asking = list($)
  try { return await asking } finally { asking = undefined }
}

export function register(on, options) {
  command = options?.command || 'hgl-ai'
  steps = options?.undo_steps ?? 5000
  listMs = options?.list_wait_ms ?? 5000
  pauseMs = (options?.list_again_seconds ?? 60) * 1000

  on('session.start', async ($, e, next) => {
    await $.command.register({
      name: 'terminal-words',
      description: "The record of the owner's words: on, off, or what it did",
      argumentHint: '[on|off]',
      immediate: true,
      isTerminalOnly: true,
    })
    isOn = (await $.store.get('on')) === true
    // What the last session was given last. From here on this one keeps its own.
    given ??= await $.store.get('given')
    return next(e)
  })

  on('command.run', { command: 'terminal-words' }, async ($, e) => {
    const word = e.args.trim()
    if (word === 'on' || word === 'off') {
      await $.store.set('on', word === 'on')
      isOn = word === 'on'
    } else if (word) {
      return { text: 'on, off, or nothing', isTextDisplayOnly: true }
    }
    const lines = [
      `The record of the terminal's words is ${isOn ? 'on' : 'off'}.`,
      `Messages: ${count.whole} typed, ${count.part} in part, ${count.out} left out.`,
    ]
    if (last !== undefined) lines.push(`The last one ${isOn ? 'is recorded as' : 'would be'}: ${last}`)
    if (waiting.length) lines.push(`Not handed over yet: ${waiting.length}. ${failed}`.trim())
    lines.push(given ? `The chat's list was given last at ${given.at}.` : "The chat's list was not given yet.")
    lines.push(`It runs ${command}, and remembers ${steps} undo steps.`)
    return { text: lines.join('\n'), isTextDisplayOnly: true }
  })

  on('prompt.edit', async ($, e, next) => {
    const r = await next(e), k = e.key
    // A line break holds no words, and a key binding brings it without its key.
    const key = e.inputText === '\n' || (!!k && !k.ctrl && !k.meta && [...e.inputText].length === 1)
    const was = e.text === box.text ? box.by : none(e.text.length)
    put(r.text, [...was.slice(0, e.start), ...new Array(e.inputText.length).fill(key), ...was.slice(e.end)])
    return r
  })

  on('prompt.change', ($, e, next) => {
    const kind = e.origin.kind, t = e.text, o = box
    if (kind === 'clear') {
      sent = o
      if (t !== o.text) { seen = new Map(); put(t, none(t.length)) }
    } else if (kind === 'undo') put(t, seen.get(t) ?? none(t.length))
    else if (kind === 'history') put(t, none(t.length))
    else {
      // What something else put in is not typed. What stands before and after it stays as it was.
      let a = 0, b = 0
      while (a < t.length && a < o.text.length && t[a] === o.text[a]) a++
      while (b < t.length - a && b < o.text.length - a && t[t.length - 1 - b] === o.text[o.text.length - 1 - b]) b++
      put(t, [...o.by.slice(0, a), ...none(t.length - a - b), ...o.by.slice(o.text.length - b)])
    }
    return next(e)
  })

  on('prompt.submit', async ($, e, next) => {
    if (e.command || e.isMeta || !OWNER.includes(e.origin.kind)) return next(e)
    // The box that this message is, or none: another app's, or a text that came another way.
    const is = b => b.text.trim() && flat(b.text, CHIP) === flat(e.text, PASTE)
    const of = e.origin.kind !== 'composer' ? undefined : [box, sent].find(is)
    if (e.origin.kind === 'composer') { box = empty(); sent = box; seen = new Map() }
    const { next: list, text } = await news($)
    // Before `next`: the turn that it begins starts before that is back. In an idle session
    // nothing older waits for its turn.
    asked = [...(e.turnId ? asked : []), e.text.trim()]
    const r = await next(text ? { ...e, context: [...(e.context ?? []), text] } : e)
    if (r.drop !== undefined) return r
    const said = of ? typed(of) : { words: '', left: true, kind: 'out' }
    count[said.kind]++
    last = said.words || MARK
    record($, 'owner', said)
    // Only now: a message that is stopped takes its list with it.
    if (list) {
      given = list
      await $.store.set('given', list)
    }
    return r
  })

  on('turn.start', ($, e, next) => {
    // The owner's words began the turn where its text is their messages and nothing else.
    let rest = e.agentId === undefined ? e.text.trim() : '', left = [...asked]
    while (rest) {
      const at = left.findIndex(t => t && rest.startsWith(t))
      if (at < 0) break
      rest = rest.slice(left[at].length).trim()
      left.splice(at, 1)
      if (!rest) { asked = left; turns.add(e.turnId) }
    }
    return next(e)
  })

  on('turn.complete', ($, e, next) => {
    if (e.agentId === undefined && turns.delete(e.turnId) && e.reason === 'answer' && e.answer.trim())
      record($, 'operator', { words: e.answer.trim(), left: false })
    return next(e)
  })

  on('tool.call', { tool: 'AskUserQuestion' }, async ($, e, next) => {
    const ran = await next(e)
    const form = ran.deny === undefined && !ran.isError ? ran.result : undefined
    // With `afkTimeoutMs` nobody chose.
    if (!form?.answers || form.afkTimeoutMs !== undefined) return ran
    const lines = []
    let left = !!form.response
    for (const { question, options } of form.questions ?? e.questions) {
      const answer = form.answers[question]
      if (typeof answer !== 'string' || !answer.trim()) continue
      const choice = chosen(answer, options ?? [])
      left ||= choice.left
      lines.push(`Asked in the session: ${question}\nChosen: ${choice.words}`)
    }
    if (form.response) lines.push(MARK)
    if (lines.length) record($, 'owner', { words: lines.join('\n\n'), left })
    return ran
  })

  on('session.end', async ($, e, next) => {
    const r = await next(e)
    // The program bounds this wait.
    await Promise.all(waiting.map(w => w.running))
    return r
  })
}
