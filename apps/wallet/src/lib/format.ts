export type Parsed<T> = { isOk: true; value: T } | { isOk: false; error: string }

export const NONE = "-"

export const ELLIPSIS = "..."

export function trimmedOrNull(text: string): string | null {
    const trimmed = text.trim()
    return trimmed === "" ? null : trimmed
}

const GRAPHEMES = new Intl.Segmenter(undefined, { granularity: "grapheme" })

export function firstGrapheme(text: string): string | undefined {
    return [...GRAPHEMES.segment(text)].at(0)?.segment
}

export const NAME_ORDER = new Intl.Collator(undefined, { sensitivity: "base", numeric: true })

export function truncateMiddle(value: string, head: number, tail: number): string {
    if (value.length <= head + tail + ELLIPSIS.length) {
        return value
    }
    return `${value.slice(0, head)}${ELLIPSIS}${value.slice(-tail)}`
}

export function withoutPrefix(address: string): string {
    return address.slice(address.indexOf(":") + 1)
}

export const WHOLE_NUMBER = /^\d+$/u

export const MAX_U32 = 4_294_967_295

export function parseWhole(raw: string, max: number, error: string): Parsed<number> {
    const trimmed = raw.trim()
    if (!WHOLE_NUMBER.test(trimmed)) {
        return { isOk: false, error }
    }
    const value = Number(trimmed)
    return value > max ? { isOk: false, error: "Enter a smaller number." } : { isOk: true, value }
}

export function parseOptionalWhole(raw: string, max: number, error: string): Parsed<number | null> {
    return raw.trim() === "" ? { isOk: true, value: null } : parseWhole(raw, max, error)
}

export const MS_PER_SECOND = 1000

export const SECONDS_PER_DAY = 86_400

export const MONTH_DAY_FORMAT = new Intl.DateTimeFormat("en-US", { month: "short", day: "numeric" })

const DAY_YEAR_FORMAT = new Intl.DateTimeFormat("en-US", {
    month: "short",
    day: "numeric",
    year: "numeric",
})

export function unixSecondsOf(unixMillis: number): number {
    return Math.floor(unixMillis / MS_PER_SECOND)
}

function pad2(part: number): string {
    return String(part).padStart(2, "0")
}

function dateOf(unixSeconds: number | null): Date | null {
    if (unixSeconds === null) {
        return null
    }
    const at = new Date(unixSeconds * MS_PER_SECOND)
    return Number.isNaN(at.getTime()) ? null : at
}

function dateText(at: Date): string {
    return `${String(at.getFullYear())}-${pad2(at.getMonth() + 1)}-${pad2(at.getDate())}`
}

export function clockText(at: Date): string {
    return `${pad2(at.getHours())}:${pad2(at.getMinutes())}`
}

export function startOfDayMs(at: Date, offsetDays = 0): number {
    return new Date(at.getFullYear(), at.getMonth(), at.getDate() + offsetDays).getTime()
}

export function formatTimestamp(unixSeconds: number): string {
    const at = dateOf(unixSeconds)
    return at === null ? NONE : `${dateText(at)} ${clockText(at)}`
}

export function dayKey(unixSeconds: number | null): string {
    const at = dateOf(unixSeconds)
    return at === null ? NONE : dateText(at)
}

export function formatDay(unixSeconds: number | null, now = new Date()): string {
    const at = dateOf(unixSeconds)
    if (at === null) {
        return "Date unavailable"
    }
    const dayStartMs = startOfDayMs(at)
    if (dayStartMs === startOfDayMs(now)) {
        return "Today"
    }
    if (dayStartMs === startOfDayMs(now, -1)) {
        return "Yesterday"
    }
    return at.getFullYear() === now.getFullYear()
        ? MONTH_DAY_FORMAT.format(at)
        : DAY_YEAR_FORMAT.format(at)
}

export function formatClock(unixSeconds: number | null): string {
    const at = dateOf(unixSeconds)
    return at === null ? NONE : clockText(at)
}

const DATE_SHAPE = /^\d{4}-\d{2}-\d{2}$/u

export function parsePastDate(raw: string): Parsed<number | null> {
    const text = raw.trim()
    if (text === "") {
        return { isOk: true, value: null }
    }
    const atMs = DATE_SHAPE.test(text) ? Date.parse(`${text}T00:00:00Z`) : Number.NaN
    if (Number.isNaN(atMs) || !new Date(atMs).toISOString().startsWith(text)) {
        return { isOk: false, error: "Enter a date such as 2023-05-31." }
    }
    return atMs > Date.now()
        ? { isOk: false, error: "Enter a date that has passed." }
        : { isOk: true, value: unixSecondsOf(atMs) }
}

const WORD_SEPARATOR = /[\s,;]+/u
const NON_LETTERS_AROUND = /^\P{Alphabetic}+|\P{Alphabetic}+$/gu

export function phraseWords(phrase: string): string[] {
    return phrase
        .split(WORD_SEPARATOR)
        .map((token) => token.replaceAll(NON_LETTERS_AROUND, ""))
        .filter((word) => word !== "")
}
