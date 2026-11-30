/**
 * Spaced-repetition scheduling for the deck: FSRS via `ts-fsrs`, plus the
 * session queue built on it. Pure apart from the clock, which every function
 * takes as a parameter, so it is testable without mocking time.
 *
 * Lazy chunk only — `ts-fsrs` must never reach the main bundle.
 *
 * # Model: FSRS-7 (ts-fsrs 6)
 *
 * The scheduler is ts-fsrs 6's `DefaultScheduler` preset — FSRS-7 with its
 * default 34 weights — with `allowModelOverride` off (below), built
 * synchronously from the same pieces (`defineScheduler` + `FSRS7Model` + the preset's middleware list, in the
 * preset's order, with the preset's config). `DefaultScheduler()` itself is
 * async because it `import()`s the selected model at run time; in this
 * chunk's single-file build (`codeSplitting: false`) that would inline every
 * model from FSRS-3 to FSRS-7, and it would make the deck's first render wait
 * on a promise for nothing. `session.test.ts` holds it to
 * `DefaultScheduler({ enableFuzz: false, allowModelOverride: false })`, so a
 * preset change in a later ts-fsrs shows up as a failing test.
 *
 * ts-fsrs 6 still offers FSRS-6 (`DefaultScheduler({ version: 'FSRS-6' })`, or
 * `FSRS6Model` here); mbr took FSRS-7 on upgrading, which ts-fsrs's migration
 * guide allows exactly when memory is rebuilt from the complete review history
 * — which is the only way mbr ever builds it (next section).
 *
 * # Replaying history instead of storing state
 *
 * Nothing but the review log is stored (in the note, as human-readable
 * `YYYY-MM-DD HH:MM - Rating` lines). A card's FSRS state — due date,
 * stability, difficulty — is recomputed on every open by feeding its sorted
 * history through `review()` from a new card created at the first review.
 * So changing the model needs no migration: the same history simply replays
 * to FSRS-7's schedule.
 *
 * # Determinism
 *
 * Fuzz is **off** (`enableFuzz: false`, also the preset's default). With fuzz
 * on, intervals are jittered by a seed derived from the card's id and review
 * count — and a replayed card gets a fresh random id on every open, so the
 * same history would replay to a different due date each time.
 *
 * # Short steps kept (`allowModelOverride: false`)
 *
 * The one departure from the preset. By default FSRS-7 replaces the learning
 * and relearning steps with its own short-term intervals whenever they are
 * longer: a new card rated Good came back in ~5 days and Hard in ~14 hours,
 * and a lapse (Again on a known card) in an hour or two — outside
 * `LEARN_AHEAD_MS`, so it never came back in the session where it was
 * missed. With the override off the steps stand — new card Again 1m, Hard
 * 6m, Good 10m; relearning 10m — so lapses and new cards are practised again
 * in the same sitting, as with FSRS-6, while FSRS-7 still sets every interval
 * once a card graduates (and Easy on a new card, which skips the steps).
 * Everything else is the preset's default: desired retention 0.9, short-term
 * scheduling on, fractional-day intervals, maximum interval 36 500 days.
 */
import { Rating as FsrsRating, State, dateChrono, defineScheduler } from 'ts-fsrs'
import {
  defaultLearningSteps,
  defaultRelearningSteps,
  DEFAULT_MAXIMUM_INTERVAL,
  schedulerDesiredRetentionMiddleware,
  schedulerFuzzingMiddleware,
  schedulerLearningStepsMiddleware,
  schedulerMaximumIntervalMiddleware,
  schedulerMonotonicIntervalMiddleware,
  schedulerScheduledDaysMiddleware,
  schedulerStatsMiddleware,
} from 'ts-fsrs/middlewares'
import { FSRS7Model, migrateFSRS7Parameters } from 'ts-fsrs/models/fsrs-7'
import type { HistoryEntry, Rating } from './history.js'
import { shuffle, type Rng } from './random.js'

/**
 * A card whose next review falls within this window of now is shown again in
 * the same session, after the cards still waiting — Anki's "learn ahead"
 * limit, and the same 20 minutes. It is what makes a lapsed card's 10-minute
 * relearning step (or a new card's 1m/6m/10m learning steps) happen *now*
 * rather than next time the deck is opened.
 */
export const LEARN_AHEAD_MS = 20 * 60 * 1000

/** `DefaultScheduler`'s FSRS-7 definition (ts-fsrs `src/scheduler/preset.ts`). */
const SCHEDULER_DEFINITION = defineScheduler({ model: FSRS7Model, chrono: dateChrono }).use(
  schedulerDesiredRetentionMiddleware,
  schedulerFuzzingMiddleware,
  schedulerStatsMiddleware,
  schedulerScheduledDaysMiddleware,
  schedulerLearningStepsMiddleware,
  schedulerMaximumIntervalMiddleware,
  schedulerMonotonicIntervalMiddleware
)

/** The scheduler every deck uses. */
export function makeScheduler() {
  return SCHEDULER_DEFINITION.create({
    // `DefaultScheduler()`'s config for FSRS-7 with fuzz and the model
    // override off (ts-fsrs `src/scheduler/default-scheduler.ts`), minus its
    // `numRelearningSteps`, which only FSRS-6's parameter migration reads.
    config: {
      fractionalDays: true,
      weights: migrateFSRS7Parameters(undefined),
      enableShortTerm: true,
      desiredRetention: 0.9,
      learningSteps: [...defaultLearningSteps],
      relearningSteps: [...defaultRelearningSteps],
      graduatingInterval: undefined,
      allowModelOverride: false,
      enableFuzz: false,
      maximumInterval: DEFAULT_MAXIMUM_INTERVAL,
      clearStatsOnForget: undefined,
    },
  })
}

/** The deck's scheduler. */
export type Scheduler = ReturnType<typeof makeScheduler>
/** A card's scheduling state (`dueAt`, `stability`, `difficulty`, `state`, …). */
export type Card = ReturnType<Scheduler['newCard']>
type Grade = typeof FsrsRating.Again | typeof FsrsRating.Hard | typeof FsrsRating.Good | typeof FsrsRating.Easy

const GRADES: Readonly<Record<Rating, Grade>> = {
  again: FsrsRating.Again,
  hard: FsrsRating.Hard,
  good: FsrsRating.Good,
  easy: FsrsRating.Easy,
}

/**
 * A card's FSRS state after its whole history, or `null` for a new card.
 *
 * Replayed oldest first whatever order `history` is in: the scheduler refuses
 * a review older than the one before it (negative elapsed time), and a
 * hand-edited note can hold its lines in any order. Reviews at the same
 * minute are fine (zero elapsed time).
 */
export function replay(scheduler: Scheduler, history: readonly HistoryEntry[]): Card | null {
  if (history.length === 0) return null
  const sorted = [...history].sort((a, b) => a.at.getTime() - b.at.getTime())
  let card = scheduler.newCard({ now: sorted[0].at })
  for (const entry of sorted) {
    card = scheduler.review({ card, grade: GRADES[entry.rating], now: entry.at }).card
  }
  return card
}

/** When each rating would make `card` due again, if given `now`. */
export function previewDue(
  scheduler: Scheduler,
  card: Card | null,
  now: Date
): Readonly<Record<Rating, Date>> {
  const due: Partial<Record<Rating, Date>> = {}
  for (const result of scheduler.preview({ card: card ?? scheduler.newCard({ now }), now })) {
    for (const rating of Object.keys(GRADES) as Rating[]) {
      if (GRADES[rating] === result.grade) due[rating] = result.card.dueAt
    }
  }
  return due as Record<Rating, Date>
}

/** The state of `card` after `rating` at `now`. */
export function rate(scheduler: Scheduler, card: Card | null, rating: Rating, now: Date): Card {
  return scheduler.review({ card: card ?? scheduler.newCard({ now }), grade: GRADES[rating], now }).card
}

/**
 * Probability of recalling `card` at `now` (0–1): the model's forgetting
 * curve over the (fractional) days since its last review. A card never
 * reviewed is certain, as in ts-fsrs 5's `get_retrievability`.
 */
export function retrievability(scheduler: Scheduler, card: Card, now: Date): number {
  if (!card.lastReviewAt) return 1
  const elapsed = Math.max(0, scheduler.chrono.difference(card.lastReviewAt, now))
  return scheduler.model.forgettingCurve(card, elapsed)
}

/** Compact interval for a rating button: `1m`, `10m`, `3h`, `4d`, `2.5mo`, `1.2y`. */
export function formatInterval(from: Date, to: Date): string {
  const minutes = Math.max(0, (to.getTime() - from.getTime()) / 60_000)
  if (minutes < 1) return '<1m'
  if (minutes < 60) return `${Math.round(minutes)}m`
  const hours = minutes / 60
  if (hours < 24) return `${Math.round(hours)}h`
  const days = hours / 24
  if (days < 30) return `${Math.round(days)}d`
  const oneDecimal = (n: number) => n.toFixed(1).replace(/\.0$/, '')
  if (days < 365) return `${oneDecimal(days / 30)}mo`
  return `${oneDecimal(days / 365)}y`
}

/** Human name for an FSRS state, for the history panel. */
export function stateName(card: Card): string {
  switch (card.state) {
    case State.New:
      return 'New'
    case State.Learning:
      return 'Learning'
    case State.Review:
      return 'Review'
    case State.Relearning:
      return 'Relearning'
    default:
      return 'Unknown'
  }
}

/** The opening order of a spaced-repetition session. */
export interface SessionPlan {
  /** Card indices to show, due reviews first, then new cards. */
  readonly queue: readonly number[]
  /** The subset of `queue` that has never been reviewed. */
  readonly fresh: ReadonlySet<number>
  /** The soonest future due date among cards not in the queue, if any. */
  readonly nextDue: Date | null
}

/**
 * Order a session.
 *
 * Due cards (due ≤ now) come first, least retrievable first — the card most
 * likely to have been forgotten is the one most worth seeing — with ties
 * broken by due date and then at random. New cards follow, shuffled (Anki's
 * "show new cards after reviews"): in document order a
 * note with little history would open on its first card every time, and the
 * reader would learn the sequence rather than the cards. No daily limits: the
 * deck is one note, not a collection of thousands.
 *
 * `rng` is `Math.random` in the deck and seeded in tests.
 */
export function planSession(
  scheduler: Scheduler,
  states: readonly (Card | null)[],
  now: Date,
  rng: Rng
): SessionPlan {
  const due: { index: number; retrievability: number; due: number; tie: number }[] = []
  const fresh: number[] = []
  let nextDue: Date | null = null
  states.forEach((card, index) => {
    if (!card) {
      fresh.push(index)
    } else if (card.dueAt.getTime() <= now.getTime()) {
      due.push({
        index,
        retrievability: retrievability(scheduler, card, now),
        due: card.dueAt.getTime(),
        tie: rng(),
      })
    } else if (!nextDue || card.dueAt.getTime() < nextDue.getTime()) {
      nextDue = card.dueAt
    }
  })
  due.sort((a, b) => a.retrievability - b.retrievability || a.due - b.due || a.tie - b.tie)
  return {
    queue: [...due.map((d) => d.index), ...shuffle(fresh, rng)],
    fresh: new Set(fresh),
    nextDue,
  }
}

/** True when a just-rated card should come round again this session. */
export function dueThisSession(card: Card, now: Date): boolean {
  return card.dueAt.getTime() - now.getTime() <= LEARN_AHEAD_MS
}

/** `in 3 days`, `in 5 hours`, `tomorrow`, in the reader's locale. */
export function relativeTime(to: Date, now: Date): string {
  const seconds = (to.getTime() - now.getTime()) / 1000
  const format = new Intl.RelativeTimeFormat(undefined, { numeric: 'auto' })
  const units: [Intl.RelativeTimeFormatUnit, number][] = [
    ['year', 365 * 86400],
    ['month', 30 * 86400],
    ['day', 86400],
    ['hour', 3600],
    ['minute', 60],
  ]
  for (const [unit, size] of units) {
    if (Math.abs(seconds) >= size) return format.format(Math.round(seconds / size), unit)
  }
  return format.format(Math.round(seconds), 'second')
}
