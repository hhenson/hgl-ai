// The mod of `terminal/` in a played session: node terminal.mjs REGISTER_MODULE
// The events have the shapes of Claude Code 2.1.354. The program itself is not run here.
import assert from 'node:assert/strict'

const MARK = '[pasted text, left out]'
const COMPOSER = { kind: 'composer' }
let loads = 0

/** What `thread since` prints with --json. */
const listed = (at = '20261224T100000Z', lines = [], rest = null) => ({
  exitCode: 0, stdout: JSON.stringify({ from: '20261224T090000Z', lines, rest, next: { at } }), stderr: '',
})

class Session {
  static async start({ on = true, options, run, news, store = new Map() } = {}) {
    const s = new Session()
    Object.assign(s, { hooks: [], ran: [], asked: [], context: [], logged: [], store, text: '', turns: 0 })
    if (on) s.store.set('on', true)
    s.run = run ?? (async () => ({ exitCode: 0, stdout: '{}', stderr: '' }))
    s.news = news ?? (async () => listed())
    s.$ = {
      command: { register: async () => ({}) },
      store: { get: async k => s.store.get(k), set: async (k, v) => void s.store.set(k, v) },
      ui: { log: line => void s.logged.push(line) },
      process: {
        run: async (argv, init) => {
          if (argv[2] === 'since') {
            s.asked.push({ argv, after: init.stdin && JSON.parse(init.stdin).at })
            return s.news(argv, init)
          }
          s.ran.push({ argv, words: init.stdin })
          return s.run(argv, init)
        },
      },
    }
    const { register } = await import(`${process.argv[2]}?${loads++}`)
    register((event, ...rest) => s.hooks.push({ event, hook: rest.pop(), only: rest[0] ?? {} }), options)
    await s.fire('session.start', {}, () => ({}))
    return s
  }

  async fire(event, e, bottom) {
    const is = h => h.event === event && Object.entries(h.only).every(([k, v]) => e[k] === v)
    const found = this.hooks.find(is)
    return found ? found.hook(this.$, e, async x => bottom(x)) : bottom(e)
  }

  // The input box, as its editor raises each edit.
  async edit(inputText, { key, start = this.text.length, end = start } = {}) {
    const text = this.text.slice(0, start) + inputText + this.text.slice(end)
    const e = { text: this.text, cursor: start, start, end, inputText, key }
    const r = await this.fire('prompt.edit', e, () => ({ text, cursor: start + inputText.length }))
    this.text = r.text
  }
  async type(words, at = this.text.length) {
    for (const c of words) {
      await this.edit(c, { key: { key: c }, start: at })
      at += c.length
    }
  }
  paste(text, at) { return this.edit(text, { start: at }) }
  back() { return this.edit('', { key: { key: 'backspace' }, start: this.text.length - 1, end: this.text.length }) }
  async change(kind, text) {
    this.text = text
    await this.fire('prompt.change', { text, cursor: text.length, origin: { kind } }, e => ({ text: e.text }))
  }

  // In an idle session the message's turn starts before the submit is back.
  async submit(sent = this.text, more = {}) {
    const e = { text: sent, wait: false, origin: COMPOSER, ...more }
    const r = await this.fire('prompt.submit', e, async x => {
      this.context.push(x.context)
      if (!x.turnId && !x.command) await this.begin(x.text)
      return { text: x.text }
    })
    if (this.text) await this.change('clear', '')
    return r
  }
  async begin(text, agentId) {
    const turnId = `t-${++this.turns}`
    await this.fire('turn.start', { text, turnId, agentId }, () => ({ turnId }))
  }
  /** The turn that began last ends. */
  end(answer, more = {}) {
    const e = { turnId: `t-${this.turns}`, answer, reason: 'answer', ...more }
    return this.fire('turn.complete', e, () => ({ text: answer }))
  }
  form(questions, result, more = {}) {
    const call = { tool: 'AskUserQuestion', questions }
    return this.fire('tool.call', call, () => ({ result: { questions, ...result }, ...more }))
  }
  async status(args = '') {
    const e = { command: 'terminal-words', args }
    return (await this.fire('command.run', e, () => ({}))).text
  }
  /** What went to the command: whose, the words, and whether something is left out. */
  recorded() {
    return this.ran.map(({ argv, words }) => [argv[argv.indexOf('--of') + 1], words, argv.includes('--left-out')])
  }
}

const cases = []
const test = (name, body) => cases.push([name, body])
/** One message, and what is recorded of it. */
const message = (name, play, words, left = words !== undefined && words.includes(MARK)) =>
  test(name, async () => {
    const s = await Session.start()
    const sent = await play(s)
    await s.submit(sent)
    assert.deepEqual(s.recorded(), [['owner', words, left || words === '']])
  })

// ---- 14 cases of the box, after page 9, "How pasted text is told from typed text" ----
message('1. typed words', s => s.type('land it today'), 'land it today')
message('2. corrected in its middle', async s => {
  await s.type('land today')
  await s.type('it ', 5)
}, 'land it today')
message('3. an undo', async s => {
  await s.type('land it')
  await s.type('!')
  await s.change('undo', 'land it')
}, 'land it')
message('4. a line break', async s => {
  await s.type('one')
  await s.edit('\n')
  await s.type('two')
}, 'one\ntwo')
message('5. an accented letter', s => s.type('déjà \u{1f600}'), 'déjà \u{1f600}')
message('6. a short paste', s => s.paste('abc123'), '')
message('7. a long paste', async s => {
  await s.type('see ')
  await s.paste('[Pasted text #1 +9 lines]')
  await s.type(' now')
  return 'see <pasted_content id="0a">\nsecret\n</pasted_content id="0a"> now'
}, `see ${MARK} now`)
message('8. a paste between typed words', async s => {
  await s.type('use ')
  await s.paste('abc123')
  await s.type(' here')
}, `use ${MARK} here`)
message('9. a paste inside a word', async s => {
  await s.type('landing')
  await s.paste('abc123', 4)
}, `land${MARK}ing`)
message('10. a paste of what was typed and deleted just before', async s => {
  await s.type('ok abc')
  for (let i = 0; i < 3; i++) await s.back()
  await s.paste('abc')
}, `ok ${MARK}`)
message('11. a terminal that does not mark a paste: one edit with no key', async s => {
  await s.type('ok ')
  await s.edit('a\nb')
}, `ok ${MARK}`)
message('12. a text from the history', s => s.change('history', 'land it'), '')
message('13. cut and put back', async s => {
  await s.type('land it')
  await s.edit('', { key: { key: 'u', ctrl: true }, start: 0, end: 7 })
  await s.edit('land it', { key: { key: 'y', ctrl: true } })
}, '')
message('14. a completion by the program', async s => {
  await s.type('read @un')
  await s.change('engine', 'read @units/owner')
}, `read @un${MARK}`)

// The rest of the 14 cases of hgl-ai#3857, comment 142805. The first two are what the program
// raises for a long paste: a change by `engine`, not an edit.
message('15. a long paste alone', async s => {
  await s.change('engine', '[Pasted text #1 +3 lines]')
  return '\n\n<pasted_content id="0a">\nsecret\n</pasted_content id="0a">\n\n'
}, '')
message('16. a long paste between typed words, as the program raises it', async s => {
  await s.type('see ')
  await s.change('engine', 'see [Pasted text #1 +3 lines]')
  await s.type(' ok')
  return 'see \n\n<pasted_content id="0a">\nsecret\n</pasted_content id="0a">\n\n ok'
}, `see ${MARK} ok`)
message('17. all of it typed and cut, then the same text pasted', async s => {
  await s.type('482913')
  await s.edit('', { key: { key: 'u', ctrl: true }, start: 0, end: 6 })
  await s.paste('482913')
}, '')
message('18. the box cleared, then the same text pasted', async s => {
  await s.type('482913')
  await s.change('clear', '')
  await s.paste('482913')
}, '')
message('19. keys that arrive in bundles', async s => {
  for (const part of ['a bur', 'st of', ' five']) await s.edit(part)
}, '')
message('20. an undo, then typed on', async s => {
  await s.type('undo this')
  await s.change('undo', 'undo ')
  await s.type('that')
}, 'undo that')
message('21. cut and put back, then typed on', async s => {
  await s.type('kill')
  await s.edit('', { key: { key: 'u', ctrl: true }, start: 0, end: 4 })
  await s.edit('kill', { key: { key: 'y', ctrl: true } })
  await s.type(' yank')
}, `${MARK} yank`)
message('22. a message that is not what stands in the box', async s => {
  await s.type('ok')
  return 'abc123'
}, '')

// ---- The table of page 9 ----
test('a message in which nothing is typed is one line, and counted', async () => {
  const s = await Session.start()
  await s.paste('abc123')
  await s.submit()
  await s.type('ok')
  await s.submit()
  await s.type('ok ')
  await s.paste('x')
  await s.submit()
  assert.deepEqual(s.recorded()[0], ['owner', '', true])
  const shown = await s.status()
  assert.match(shown, /1 typed, 1 in part, 1 left out/)
  assert.ok(!shown.includes('abc123'))
})
test('another app leaves out each message, and what is not the owner is nothing', async () => {
  const s = await Session.start()
  await s.submit('from the phone', { origin: { kind: 'bridge' } })
  await s.submit('from an app with no events of its box')
  assert.deepEqual(s.recorded(), [['owner', '', true], ['owner', '', true]])
  for (const kind of ['task-notification', 'peer', 'channel', 'plugin', 'scheduled-trigger', 'a-new-one'])
    await s.submit('a build is done', { origin: { kind } })
  await s.type('/compact')
  await s.submit(undefined, { command: { name: 'compact' } })
  assert.equal(s.ran.length, 2)
})
test('the last text of a turn that the owner began', async () => {
  const s = await Session.start()
  await s.type('ok')
  await s.submit()
  await s.end('It lands next.')
  assert.deepEqual(s.recorded(), [['owner', 'ok', false], ['operator', 'It lands next.', false]])
  // Turns that something else began, also with the same words in them.
  for (const text of ['the build is done: ok', 'ok, the build is done', 'ok', '']) {
    await s.begin(text)
    await s.end('The build passed.')
  }
  // A subagent's, an interrupted one, and one with no text.
  await s.type('ok')
  await s.submit()
  await s.begin('ok', 'a1')
  await s.end('Part of it.', { agentId: 'a1' })
  for (const more of [{ reason: 'aborted' }, { answer: ' ' }]) {
    await s.type('ok')
    await s.submit()
    await s.end('Part of it.', more)
  }
  assert.equal(s.recorded().filter(r => r[0] === 'operator').length, 1)
})
test('messages that wait for a running turn begin the next one', async () => {
  const s = await Session.start()
  await s.begin('the build is done')
  for (const words of ['one', 'two']) {
    await s.type(words)
    await s.submit(undefined, { turnId: 't-1' })
  }
  await s.end('The build passed.')
  await s.begin('one\ntwo')
  await s.end('Both.')
  assert.deepEqual(s.recorded().slice(2), [['operator', 'Both.', false]])
})
test('a choice in a form', async () => {
  const s = await Session.start()
  const options = ['Yes', 'Yes, later', 'No'].map(label => ({ label }))
  const q = question => ({ question, options })
  await s.form([q('Land it?')], { answers: { 'Land it?': 'Yes, later' } })
  await s.form([q('Which?')], { answers: { 'Which?': 'No, Yes' } })
  await s.form([q('Land it?')], { answers: { 'Land it?': 'token abc123' } })
  await s.form([q('Land it?')], { answers: {}, response: 'abc123' })
  assert.deepEqual(s.recorded(), [
    ['owner', 'Asked in the session: Land it?\nChosen: Yes, later', false],
    ['owner', 'Asked in the session: Which?\nChosen: No, Yes', false],
    ['owner', `Asked in the session: Land it?\nChosen: ${MARK}`, true],
    ['owner', MARK, true],
  ])
  // Nobody chose.
  await s.form([q('Land it?')], { answers: { 'Land it?': 'Yes' }, afkTimeoutMs: 1 })
  await s.form([q('Land it?')], undefined, { result: undefined, deny: 'no' })
  assert.equal(s.ran.length, 4)
})

// ---- The hand-over ----
test('the command: no words among its arguments, a day and an id', async () => {
  const s = await Session.start({ options: { command: '/opt/hgl-ai' } })
  await s.type('land it')
  await s.submit()
  const { argv } = s.ran[0]
  const day = argv[argv.indexOf('--day') + 1], id = argv[argv.indexOf('--id') + 1]
  assert.match(day, /^\d{4}-\d\d-\d\d$/)
  assert.match(id, /^[0-9a-f-]{36}$/)
  assert.deepEqual(argv, ['/opt/hgl-ai', 'thread', 'record', '--json', '--of', 'owner', '--day', day, '--id', id,
    '--body-file', '-'])
})
test('a command that fails: the session goes on, one line, and the words go again', async () => {
  let run = async () => { throw new Error('not found') }
  const s = await Session.start({ run: (...a) => run(...a) })
  for (const words of ['one', 'two']) {
    await s.type(words)
    assert.equal((await s.submit()).text, words)
    await s.fire('session.end', {}, () => ({}))
  }
  assert.deepEqual(s.logged, ['terminal words: hgl-ai did not run: not found'])
  assert.match(await s.status(), /Not handed over yet: 2/)
  // The command is there and keeps the words itself: they do not go again.
  run = async () => ({ exitCode: 10, stdout: '{"kept":true}', stderr: 'owner: not recorded yet\n' })
  s.ran.length = 0
  await s.type('three')
  await s.submit()
  await s.fire('session.end', {}, () => ({}))
  assert.deepEqual(s.recorded().map(r => r[1]), ['one', 'two', 'three'])
  assert.equal(s.logged.length, 2)
  s.ran.length = 0
  await s.type('four')
  await s.submit()
  assert.deepEqual(s.recorded().map(r => r[1]), ['four'])
})
test('a command that does not end holds up nothing', async () => {
  const s = await Session.start({ run: () => new Promise(() => {}) })
  await s.type('one')
  await s.submit()
  await s.end('Done.')
  assert.equal(s.ran.length, 2)
})
test('off until it is switched on, and for the next session too', async () => {
  const s = await Session.start({ on: false })
  await s.type('a ')
  await s.paste('b')
  await s.submit()
  await s.end('Done.')
  assert.equal(s.ran.length, 0)
  assert.ok((await s.status()).includes(`is off.`) && (await s.status()).includes(`would be: a ${MARK}`))
  await s.status('on')
  await s.type('c')
  await s.submit()
  assert.ok(s.store.get('on') === true && s.ran.length === 1)
  await s.status('off')
  await s.type('d')
  await s.submit()
  assert.ok(s.store.get('on') === false && s.ran.length === 1)
  assert.equal(await s.status('maybe'), 'on, off, or nothing')
})
test('a message that another mod stops is not recorded', async () => {
  const s = await Session.start()
  await s.type('land it')
  const e = { text: s.text, origin: COMPOSER }
  const r = await s.fire('prompt.submit', e, () => ({ drop: 'no' }))
  assert.ok(r.drop === 'no' && s.ran.length === 0)
})

// ---- What the chat decided and changed ----
test('the list goes with the next message, once, and nothing where there is nothing', async () => {
  let give = listed('20261224T100000Z', ['decision c-1/d-1: Weekly.'], '3 more: all')
  const s = await Session.start({ on: false, news: async () => give })
  await s.submit('one')
  give = listed('20261224T110000Z')
  await s.submit('two')
  await s.submit('three')
  const [first, ...rest] = s.context
  assert.equal(first.length, 1)
  const lines = first[0].split('\n')
  assert.match(lines[0], /since 20261224T090000Z.*no message of the owner/)
  assert.deepEqual(lines.slice(1), ['decision c-1/d-1: Weekly.', '3 more: all'])
  assert.deepEqual(rest, [undefined, undefined])
  const argv = ['hgl-ai', 'thread', 'since', '--json']
  const next = [...argv, '--after-file', '-']
  assert.deepEqual(s.asked, [
    { argv, after: undefined },
    { argv: next, after: '20261224T100000Z' },
    { argv: next, after: '20261224T110000Z' },
  ])
  // Nothing is recorded while that is off.
  assert.equal(s.ran.length, 0)
})
test('only a message of the owner asks for it', async () => {
  const s = await Session.start()
  await s.submit('a build is done', { origin: { kind: 'task-notification' } })
  await s.submit('/compact', { command: { name: 'compact' } })
  assert.equal(s.asked.length, 0)
})
test('two sessions side by side: each goes on from its own list, and a new one from the last', async () => {
  const store = new Map()
  const at = time => async () => listed(time)
  const a = await Session.start({ store, news: at('20261224T100000Z') })
  const b = await Session.start({ store, news: at('20261224T120000Z') })
  await a.submit('one')
  await b.submit('one')
  await a.submit('two')
  assert.equal(b.asked[0].after, undefined)
  assert.equal(a.asked[1].after, '20261224T100000Z')
  await b.submit('two')
  assert.equal(b.asked[1].after, '20261224T120000Z')
  const c = await Session.start({ store })
  await c.submit('one')
  assert.equal(c.asked[0].after, '20261224T120000Z')
})
test('a lost hub: one line, the message goes, and the next list has it all', async () => {
  let give = async () => ({ exitCode: 10, stdout: '{}', stderr: 'owner: the hub is not reached\n' })
  const options = { list_again_seconds: 0 }
  const s = await Session.start({ on: false, options, news: (...a) => give(...a) })
  assert.equal((await s.submit('one')).text, 'one')
  await s.submit('two')
  const line = 'What the chat decided and changed is not known: owner: the hub is not reached'
  assert.deepEqual([s.logged, s.context], [[line], [[line], undefined]])
  // One that takes too long is stopped by the program.
  give = async (argv, { timeoutMs }) => { throw new Error(`timed out after ${timeoutMs} ms`) }
  await s.submit('three')
  assert.match(s.logged[1], /timed out after 5000 ms/)
  give = async () => listed(undefined, ['change c-1/x: Six.'])
  await s.submit('four')
  assert.equal(s.asked[3].after, undefined)
  assert.match(s.context[3][0], /Six\./)
})
test('after a failure no message waits for the list until the pause is over', async () => {
  const real = Date.now
  let now = 0
  Date.now = () => now
  try {
    const s = await Session.start({ news: async () => { throw new Error('timed out') } })
    await s.submit('one')
    now = 59999
    await s.submit('two')
    assert.equal(s.asked.length, 1)
    now = 60000
    await s.submit('three')
    assert.equal(s.asked.length, 2)
  } finally { Date.now = real }
})
test('a message that is stopped does not use the list up', async () => {
  const s = await Session.start({ news: async () => listed(undefined, ['change c-1/x: Six.']) })
  await s.fire('prompt.submit', { text: 'one', origin: COMPOSER }, () => ({ drop: 'no' }))
  await s.submit('two')
  assert.equal(s.asked[1].after, undefined)
})
test('a message that comes while the list is asked for waits, and goes without it', async () => {
  let give
  const s = await Session.start({ news: () => new Promise(done => { give = done }) })
  const both = [s.submit('one'), s.submit('two', { turnId: 't-1' })]
  give(listed(undefined, ['change c-1/x: Six.']))
  await Promise.all(both)
  assert.equal(s.asked.length, 1)
  assert.deepEqual(s.context.map(c => c?.length), [1, undefined])
})

let bad = 0
for (const [name, body] of cases) {
  try {
    await body()
    console.log(`ok   ${name}`)
  } catch (e) {
    bad++
    console.log(`FAIL ${name}\n${e.stack}`)
  }
}
console.log(`${cases.length - bad} of ${cases.length} passed`)
process.exit(bad ? 1 : 0)
