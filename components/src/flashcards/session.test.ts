import { describe, expect, it } from 'vitest'
import { DefaultScheduler, Rating as FsrsRating, State } from 'ts-fsrs'
import { parseHistory } from './history.js'
import {
  LEARN_AHEAD_MS,
  dueThisSession,
  formatInterval,
  makeScheduler,
  planSession,
  previewDue,
  rate,
  relativeTime,
  replay,
  retrievability,
} from './session.js'
import { seededRng } from './test-fixtures.js'

const scheduler = makeScheduler()
const MINUTE = 60_000
const DAY = 24 * 60 * MINUTE

describe('replay', () => {
  it('is null for a card with no history', () => {
    expect(replay(scheduler, [])).toBeNull()
  })

  it('is deterministic: the same log always gives the same schedule', () => {
    const history = parseHistory([
      '2026-10-01 08:00 - Good',
      '2026-10-01 08:10 - Good',
      '2026-10-03 09:00 - Hard',
      '2026-10-08 19:30 - Easy',
    ])
    const a = replay(scheduler, history)!
    const b = replay(makeScheduler(), history)!
    expect(a.dueAt).toEqual(b.dueAt)
    expect(a.stability).toBe(b.stability)
    expect(a.difficulty).toBe(b.difficulty)
    expect(a.reps).toBe(4)
    expect(a.state).toBe(State.Review)
  })

  it('replays an out-of-order history oldest first instead of throwing', () => {
    // The scheduler refuses a review older than the previous one; a
    // hand-edited note may list its lines in any order.
    const lines = ['2026-10-01 08:00 - Good', '2026-10-03 09:00 - Hard', '2026-10-08 19:30 - Easy']
    const sorted = replay(scheduler, parseHistory(lines))!
    const shuffled = [2, 0, 1].map((i) => parseHistory([lines[i]])[0])
    expect(replay(scheduler, shuffled)!.dueAt).toEqual(sorted.dueAt)
  })

  it('accepts several reviews in the same minute', () => {
    const card = replay(
      scheduler,
      parseHistory(['2026-10-01 08:00 - Again', '2026-10-01 08:00 - Again', '2026-10-01 08:00 - Good'])
    )!
    expect(card.reps).toBe(3)
    expect(Number.isFinite(card.dueAt.getTime())).toBe(true)
  })

  it('matches stepping through `rate` one review at a time', () => {
    const history = parseHistory(['2026-10-01 08:00 - Again', '2026-10-01 08:02 - Good'])
    const stepped = rate(scheduler, rate(scheduler, null, 'again', history[0].at), 'good', history[1].at)
    expect(replay(scheduler, history)!.dueAt).toEqual(stepped.dueAt)
  })

  it('treats a Fail line exactly like Again', () => {
    const fail = replay(scheduler, parseHistory(['2026-10-01 08:00 - Fail']))!
    const again = replay(scheduler, parseHistory(['2026-10-01 08:00 - Again']))!
    expect(fail.dueAt).toEqual(again.dueAt)
  })

  it("schedules exactly as ts-fsrs's DefaultScheduler (FSRS-7, fuzz and model override off)", async () => {
    // `makeScheduler` rebuilds the async preset synchronously, with the same
    // two options off; this pins the two together so a preset change in a
    // later ts-fsrs fails here.
    const preset = await DefaultScheduler({ enableFuzz: false, allowModelOverride: false })
    const grades = { again: FsrsRating.Again, hard: FsrsRating.Hard, good: FsrsRating.Good, easy: FsrsRating.Easy }
    const histories = [
      ['2026-10-01 08:00 - Good'],
      ['2026-10-01 08:00 - Again', '2026-10-01 08:01 - Good', '2026-10-01 08:11 - Good'],
      ['2026-09-01 08:00 - Easy', '2026-10-20 08:00 - Again', '2026-10-20 10:00 - Good', '2026-11-02 08:00 - Hard'],
      ['2026-10-01 08:00 - Hard', '2026-10-01 22:00 - Hard', '2026-10-05 08:00 - Easy'],
    ]
    for (const lines of histories) {
      const history = parseHistory(lines)
      let expected = preset.newCard({ now: history[0].at })
      for (const entry of history) {
        expected = preset.review({ card: expected, grade: grades[entry.rating], now: entry.at }).card
      }
      const card = replay(scheduler, history)!
      expect(card.dueAt).toEqual(expected.dueAt)
      expect(card.stability).toBe(expected.stability)
      expect(card.stabilityFast).toBe(expected.stabilityFast)
      expect(card.difficulty).toBe(expected.difficulty)
      expect(card.state).toBe(expected.state)
    }
  })
})

describe('previewDue', () => {
  it('orders the four ratings from soonest to latest', () => {
    const now = new Date(2026, 9, 6, 12)
    for (const card of [null, replay(scheduler, parseHistory(['2026-09-20 08:00 - Good']))]) {
      const due = previewDue(scheduler, card, now)
      expect(due.again.getTime()).toBeLessThanOrEqual(due.hard.getTime())
      expect(due.hard.getTime()).toBeLessThanOrEqual(due.good.getTime())
      expect(due.good.getTime()).toBeLessThan(due.easy.getTime())
    }
  })

  it('keeps the 1m / 10m learning steps for a new card', () => {
    // Again and Good are the steps; Hard is halfway between them (5.5m).
    // Easy skips the steps, so its interval is FSRS-7's (model-derived from
    // the default weights at 90% retention: ~53.9 days, rounded to the
    // minute so a weight refresh that moves it by seconds does not fail).
    const now = new Date(2026, 9, 6, 12)
    const due = previewDue(scheduler, null, now)
    expect(due.again.getTime() - now.getTime()).toBe(MINUTE)
    expect(due.hard.getTime() - now.getTime()).toBe(5.5 * MINUTE)
    expect(due.good.getTime() - now.getTime()).toBe(10 * MINUTE)
    expect(Math.round((due.easy.getTime() - now.getTime()) / MINUTE)).toBe(77_572)
  })
})

describe('planSession', () => {
  const now = new Date(2026, 9, 20, 12)
  const long = replay(scheduler, parseHistory(['2026-01-01 08:00 - Easy'])) // long overdue
  const recent = replay(scheduler, parseHistory(['2026-10-18 08:00 - Good'])) // learning, due
  const future = replay(scheduler, parseHistory(['2026-10-19 08:00 - Easy'])) // not yet due

  it('puts due cards first, least retrievable first, then the new cards', () => {
    const plan = planSession(scheduler, [null, recent, long, null, future], now, seededRng(1))
    expect(plan.queue.slice(0, 2)).toEqual([2, 1])
    expect([...plan.queue.slice(2)].sort()).toEqual([0, 3])
    expect([...plan.fresh].sort()).toEqual([0, 3])
    expect(plan.nextDue).toEqual(future!.dueAt)
    // Least retrievable first really is what orders them.
    expect(retrievability(scheduler, long!, now)).toBeLessThan(retrievability(scheduler, recent!, now))
  })

  it('shuffles new cards rather than keeping document order', () => {
    const states = Array.from({ length: 12 }, () => null)
    const documentOrder = states.map((_, i) => i)
    const plans = [1, 2, 3, 4, 5].map((seed) => planSession(scheduler, states, now, seededRng(seed)).queue)
    for (const queue of plans) expect([...queue].sort((a, b) => a - b)).toEqual(documentOrder)
    // Not document order, and not a fixed permutation either: the first card varies.
    expect(plans.some((queue) => queue.join() !== documentOrder.join())).toBe(true)
    expect(new Set(plans.map((queue) => queue[0])).size).toBeGreaterThan(1)
    // Seeded, so reproducible.
    expect(planSession(scheduler, states, now, seededRng(3)).queue).toEqual(plans[2])
  })

  it('keeps due cards ahead of new ones, and breaks equal retrievability at random', () => {
    // Two copies of one history: identical retrievability and due date.
    const twin = replay(scheduler, parseHistory(['2026-01-01 08:00 - Easy']))
    const states = [null, twin, null, twin, recent]
    const firsts = new Set<number>()
    for (let seed = 1; seed <= 20; seed++) {
      const queue = planSession(scheduler, states, now, seededRng(seed)).queue
      // Long-overdue twins are least retrievable, then `recent`, then the new cards.
      expect([...queue.slice(0, 2)].sort()).toEqual([1, 3])
      expect(queue[2]).toBe(4)
      expect([...queue.slice(3)].sort()).toEqual([0, 2])
      firsts.add(queue[0])
    }
    expect(firsts).toEqual(new Set([1, 3]))
  })

  it('has an empty queue and a next due date when nothing is due', () => {
    const plan = planSession(scheduler, [future], now, seededRng(1))
    expect(plan.queue).toEqual([])
    expect(plan.nextDue).toEqual(future!.dueAt)
  })
})

describe('session helpers', () => {
  it('re-queues only cards due within the learn-ahead window', () => {
    const now = new Date(2026, 9, 6, 12)
    const again = rate(scheduler, null, 'again', now)
    const easy = rate(scheduler, null, 'easy', now)
    expect(dueThisSession(again, now)).toBe(true)
    expect(dueThisSession(easy, now)).toBe(false)
    expect(LEARN_AHEAD_MS).toBe(20 * MINUTE)
  })

  it('brings a lapsed card back this session, after the 10m relearning step', () => {
    // With the model override off, Again on a card in review takes the 10m
    // relearning step (FSRS-7's own interval would be ~108 minutes, past the
    // learn-ahead window).
    const now = new Date(2026, 9, 6, 12)
    const known = replay(scheduler, parseHistory(['2026-09-01 08:00 - Good', '2026-09-10 08:00 - Good']))
    const lapsed = rate(scheduler, known, 'again', now)
    expect(lapsed.state).toBe(State.Relearning)
    expect(lapsed.dueAt.getTime() - now.getTime()).toBe(10 * MINUTE)
    expect(dueThisSession(lapsed, now)).toBe(true)
  })

  it('treats a never-reviewed card as certain to be recalled', () => {
    const now = new Date(2026, 9, 6, 12)
    expect(retrievability(scheduler, scheduler.newCard({ now }), now)).toBe(1)
  })

  it('formats intervals compactly', () => {
    const t = new Date(2026, 0, 1)
    const at = (ms: number) => new Date(t.getTime() + ms)
    expect(formatInterval(t, at(20_000))).toBe('<1m')
    expect(formatInterval(t, at(10 * MINUTE))).toBe('10m')
    expect(formatInterval(t, at(5 * 60 * MINUTE))).toBe('5h')
    expect(formatInterval(t, at(3 * DAY))).toBe('3d')
    expect(formatInterval(t, at(75 * DAY))).toBe('2.5mo')
    expect(formatInterval(t, at(60 * DAY))).toBe('2mo')
    expect(formatInterval(t, at(438 * DAY))).toBe('1.2y')
  })

  it('describes relative times', () => {
    const now = new Date(2026, 0, 1, 12)
    expect(relativeTime(new Date(now.getTime() + 3 * DAY), now)).toMatch(/3 days/)
  })
})
