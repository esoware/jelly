import type { Amount, ChainId, KnownParty, TxDirection, TxEntry } from "@/ipc/bindings.gen.ts"
import { isZeroAmount, pow10 } from "@/lib/amount.ts"
import {
    assetChain,
    assetDecimals,
    assetKey,
    canCarryData,
    chainMeta,
    formatAssetAmount,
} from "@/lib/chain.ts"
import { PRICE_DECIMALS, fiatValue, formatFiat, isPriceStale, priceForAsset } from "@/lib/fiat.ts"
import type { Prices } from "@/lib/fiat.ts"
import { dayKey, formatDay, truncateMiddle } from "@/lib/format.ts"

const TXID_HEAD_CHARS = 8
const TXID_TAIL_CHARS = 6

export const DIRECTION_TITLES: Record<TxDirection, string> = {
    incoming: "Received",
    outgoing: "Sent",
    self: "Self transfer",
}

export function txTitle(row: TxEntry, symbol: string, shouldNameNative: boolean): string {
    if (row.call !== null) {
        return row.call === "approval" ? "Token approval" : "Approval revoked"
    }
    if (row.isCancel) {
        return "Cancellation"
    }
    const isCall = row.direction === "outgoing" && canCarryData(row.asset) && !hasNotRun(row)
    if (isCall && isZeroAmount(row.amount)) {
        return "Contract call"
    }
    const title = row.paysFor === null ? DIRECTION_TITLES[row.direction] : "Speed-up"
    return row.asset.kind === "token" || shouldNameNative ? `${title} ${symbol}` : title
}

export const DIRECTION_PARTIES: Record<TxDirection, string> = {
    incoming: "From",
    outgoing: "To",
    self: "To",
}

export function partyName(party: KnownParty | null): string | null {
    return party === null ? null : (party.name ?? "Your address")
}

export const TX_DIRECTIONS: readonly TxDirection[] = ["incoming", "outgoing", "self"]

export function isTxDirection(value: string): value is TxDirection {
    return Object.hasOwn(DIRECTION_TITLES, value)
}

export function directionSign(direction: TxDirection): bigint {
    return direction === "outgoing" ? -1n : 1n
}

export function txKey({ txid, asset }: Pick<TxEntry, "txid" | "asset">): string {
    return `${txid}:${assetKey(asset)}`
}

type TxProgress = "pending" | "confirming" | "confirmed"

export const TX_PROGRESS_LABELS: Record<TxProgress, string> = {
    pending: "Pending",
    confirming: "Confirming",
    confirmed: "Confirmed",
}

export function txProgress(chain: ChainId, confirmations: number): TxProgress {
    if (confirmations <= 0) {
        return "pending"
    }
    return confirmations < chainMeta(chain).settledConfirmations ? "confirming" : "confirmed"
}

type TxListEntry =
    | { kind: "day"; key: string; label: string }
    | { kind: "tx"; key: string; row: TxEntry }

export function txListEntries(rows: readonly TxEntry[], now: Date): TxListEntry[] {
    const entries: TxListEntry[] = []
    let currentDay: string | null = null
    for (const row of rows) {
        const isPending = isPendingSend(row)
        const day = isPending ? "pending" : dayKey(row.timestampUnixSecs)
        if (day !== currentDay) {
            currentDay = day
            entries.push({
                kind: "day",
                key: `${day}:${txKey(row)}`,
                label: isPending ? "Pending" : formatDay(row.timestampUnixSecs, now),
            })
        }
        entries.push({ kind: "tx", key: txKey(row), row })
    }
    return entries
}

export function outcomeLabel(row: TxEntry): string | null {
    switch (row.outcome) {
        case "failed": {
            return "Failed"
        }
        case "replaced": {
            return row.direction === "incoming" ? "Not received" : "Replaced"
        }
        case "success":
        case "unknown": {
            return null
        }
    }
}

export function hasNotRun(row: TxEntry): boolean {
    return outcomeLabel(row) !== null
}

export function isBalanceChange(row: TxEntry): boolean {
    return row.detection === "balance_delta" && row.outcome === "unknown"
}

export function shownAmount(row: TxEntry): Amount | null {
    return row.paysFor === null ? row.amount : row.fee
}

export function shownDirection(row: TxEntry): TxDirection {
    return row.paysFor === null ? row.direction : "outgoing"
}

export const UNSEEN_LABEL = "Not seen on the network"

export function isPendingSend(row: TxEntry): boolean {
    return (
        row.confirmations <= 0 &&
        !hasNotRun(row) &&
        (row.direction === "outgoing" || row.direction === "self")
    )
}

export function canBumpFee(row: TxEntry): boolean {
    return isPendingSend(row) && chainMeta(assetChain(row.asset)).canBumpFee
}

export function canCancel(row: TxEntry): boolean {
    const chain = chainMeta(assetChain(row.asset))
    const isReturn = row.direction === "self" || (chain.canPoolSources && row.party?.isOwn === true)
    return isPendingSend(row) && chain.canCancel && !isReturn
}

const CENT = pow10(PRICE_DECIMALS - 2)

export function describeIncomingTx(row: TxEntry, prices: Prices): string | null {
    if (row.direction !== "incoming" || hasNotRun(row)) {
        return null
    }
    const price = isPriceStale(row.asset, prices) ? null : priceForAsset(row.asset, prices)
    const value = fiatValue(row.amount, assetDecimals(row.asset), price)
    const isDust = value === null ? BigInt(row.amount) <= 1n : value < CENT
    if (isDust) {
        return null
    }
    const fiat = value === null ? "" : ` (${formatFiat(value, prices.currency)})`
    const amount = `${formatAssetAmount(row.amount, row.asset)}${fiat}`
    return isBalanceChange(row)
        ? amount
        : `${amount} - ${truncateMiddle(row.txid, TXID_HEAD_CHARS, TXID_TAIL_CHARS)}`
}
