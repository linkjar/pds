// The two rows of SPEC 7.3 that depend on configured limits, with the
// limits made small: a five-second backfill window and a subscriber buffer
// of five events.

import assert from 'node:assert/strict'
import { type Frame, isEvent, subscribe } from '../../src/lib/firehose.ts'
import { summariseAll } from '../../src/oracles/firehose.ts'
import { scenario } from '../../src/scenario.ts'
import { HOSTS } from '../../src/stack/targets.ts'

const NOTE = 'com.example.parity.note'

scenario('01-cursor-limits', { timeoutMs: 180_000 }, async (s) => {
  const alice = await s.createAccount('alice', {}, { silent: true })
  const write = (rkey: string, record: Record<string, unknown>) =>
    s.http('write', { method: 'POST', path: '/xrpc/com.atproto.repo.applyWrites', json: { repo: alice.did, writes: [{ $type: 'com.atproto.repo.applyWrites#create', collection: NOTE, rkey, value: { $type: NOTE, ...record } }] }, auth: alice, silent: true })

  // A cursor older than PDS_REPO_BACKFILL_LIMIT_MS: an #info frame, then the events still in the window.
  assert.equal((await write('old', { n: 1 })).status, 200)
  await new Promise((resolve) => setTimeout(resolve, 6_500))
  const recent = await write('recent', { n: 2 })
  assert.equal(recent.status, 200)
  const outdated = subscribe(s.target, HOSTS.pds, 1)
  s.onCleanup(() => outdated.close())
  await outdated.waitFor((f) => isEvent(f) && f.type === '#commit')
  await outdated.settle()
  s.note('cursor older than the backfill window', await summariseAll(outdated.frames))
  const [info, ...rest] = outdated.frames.filter(isEvent)
  assert.equal(info!.type, '#info')
  assert.equal(info!.body.name, 'OutdatedCursor')
  assert.equal(rest.length, 1, 'only the event inside the window follows')
  assert.equal(rest[0]!.body.rev, recent.json.commit.rev)

  // cursor=0 against the same window.
  const fromZero = subscribe(s.target, HOSTS.pds, 0)
  s.onCleanup(() => fromZero.close())
  await fromZero.waitFor((f) => isEvent(f) && f.type === '#commit')
  await fromZero.settle()
  s.note('cursor=0 with events older than the window', (await summariseAll(fromZero.frames)).map((e) => e.type))

  // The two subscriptions above would take every commit below as well.
  outdated.close()
  fromZero.close()

  // A subscriber that stops reading. The server cannot tell until the
  // transport is full: the socket buffers at each hop between it and the
  // reader, here the server, the edge and the port forward of the host. The
  // kernel sizes them as data flows, up to tcp_rmem and tcp_wmem at each
  // hop, so what they hold differs from run to run. Once they are full the
  // server's own buffer of five events overflows and the server ends the
  // stream with ConsumerTooSlow.
  //
  // A burst that the transport took whole shows nothing: the reader resumes,
  // gets every commit, and the next burst is twice as long. The third is
  // larger than three hops hold with 32 MiB to receive and 4 MiB to send.
  let commits = 0
  let last: Frame | undefined
  const slow = subscribe(s.target, HOSTS.pds, undefined, {
    keep: false,
    onFrame: (frame) => {
      if (isEvent(frame) && frame.type === '#commit') commits++
      last = frame
    },
  })
  await slow.quiet()
  const filler = 'x'.repeat(900_000)
  let written = 0
  let closed: { code: number } | null | undefined = null
  for (const burst of [60, 120, 240]) {
    slow.pause()
    for (let i = 0; i < burst; i++) assert.equal((await write(`big-${String(written++).padStart(3, '0')}`, { filler })).status, 200)
    slow.resume()
    // The stream ends, or every commit arrives, or neither within the deadline.
    closed = await Promise.race([slow.closed, until(() => commits === written, 30_000)])
    if (closed !== null) break
  }
  s.note('a subscriber that stopped reading', { last: last?.kind === 'error' ? { error: last.error, message: last.message } : last?.kind, closed: closed ?? null })
  assert.ok(closed, commits === written ? 'the server closed the stream of a subscriber that the transport could not hide' : 'the server closed the stream')
  assert.equal(last?.kind, 'error')
  assert.equal((last as { error: string }).error, 'ConsumerTooSlow')
  assert.ok(commits < written, 'the stream ended before every event was delivered')
})

/** Resolves with `null` once `done` holds, and with `undefined` when it does not within `timeoutMs`. */
async function until(done: () => boolean, timeoutMs: number): Promise<null | undefined> {
  const deadline = Date.now() + timeoutMs
  while (!done()) {
    if (Date.now() >= deadline) return undefined
    await new Promise((resolve) => setTimeout(resolve, 50))
  }
  return null
}
