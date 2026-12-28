import type { QueryClient } from "@tanstack/react-query"

import type { ChainId, SearchOutcome, SearchProgress } from "@/ipc/bindings.gen.ts"
import { attempt, hasCode, ipc, progressChannel } from "@/ipc/client.ts"
import { describeFailure } from "@/lib/failure.ts"
import { createSignal } from "@/lib/signal.ts"
import { addressKeys, addressQueries } from "@/query/address.ts"
import { moneyKeys } from "@/query/money.ts"
import { txKeys } from "@/query/tx.ts"
import { useSignal } from "@/store.ts"
import { notify } from "@/ui/toast.tsx"

export type AddressSearch =
    | { status: "running"; progress: SearchProgress }
    | { status: "ended"; outcome: SearchOutcome }
    | { status: "failed"; message: string }

type AddressSearches = Partial<Readonly<Record<ChainId, AddressSearch>>>

const REFRESH_DELAY_MS = 1000

export const NOTHING_FOUND_TEXT = "No other used addresses were found."

export const INCOMPLETE_TEXT = "Jelly could not check every address. Search again to look for more."

const NO_SEARCHES: AddressSearches = {}

const searchState = createSignal<AddressSearches>(NO_SEARCHES)

const runs = new Map<ChainId, symbol>()

export function useAddressSearches(): AddressSearches {
    return useSignal(searchState)
}

function isAnyRunning(): boolean {
    return Object.values(searchState.get()).some((search) => search.status === "running")
}

export function addedText(count: number): string {
    return count === 1 ? "Added 1 address." : `Added ${String(count)} addresses.`
}

function announceEnd(): void {
    const searches = Object.values(searchState.get())
    const outcomes = searches.flatMap((search) =>
        search.status === "ended" ? [search.outcome] : [],
    )
    if (searches.length === outcomes.length && outcomes.every((row) => row.ending === "stopped")) {
        return
    }
    const added = outcomes.reduce((sum, row) => sum + row.added, 0)
    const isPartial =
        searches.length > outcomes.length || outcomes.some((row) => row.ending === "incomplete")
    if (isPartial) {
        notify.warning(
            "Address search ended early",
            added === 0 ? INCOMPLETE_TEXT : `${addedText(added)} ${INCOMPLETE_TEXT}`,
        )
    } else {
        notify.success(
            "Address search finished",
            added === 0 ? NOTHING_FOUND_TEXT : addedText(added),
        )
    }
}

export function resetAddressSearches(): void {
    runs.clear()
    searchState.set(NO_SEARCHES)
}

async function runSearch(client: QueryClient, chain: ChainId): Promise<void> {
    const run = Symbol(chain)
    runs.set(chain, run)
    let listed = 0
    let refreshTimer: ReturnType<typeof setTimeout> | null = null

    function record(next: AddressSearch): void {
        if (runs.get(chain) === run) {
            searchState.set({ ...searchState.get(), [chain]: next })
        }
    }

    function refreshList(): void {
        refreshTimer = null
        void client.invalidateQueries({ queryKey: addressQueries.list(chain).queryKey })
    }

    record({ status: "running", progress: { checked: 0, added: 0 } })
    const channel = progressChannel<SearchProgress>((progress) => {
        if (searchState.get()[chain]?.status !== "running" || runs.get(chain) !== run) {
            return
        }
        record({ status: "running", progress })
        if (progress.added > listed) {
            listed = progress.added
            refreshTimer ??= setTimeout(refreshList, REFRESH_DELAY_MS)
        }
    })
    try {
        record({ status: "ended", outcome: await ipc.findUsedAddresses(chain, channel) })
    } catch (error) {
        if (hasCode(error, "locked")) {
            if (runs.get(chain) === run) {
                resetAddressSearches()
            }
            return
        }
        record({ status: "failed", message: describeFailure(error) })
    }
    if (runs.get(chain) !== run) {
        return
    }
    for (const queryKey of [addressKeys.root, moneyKeys.root, txKeys.root]) {
        void client.invalidateQueries({ queryKey })
    }
    if (!isAnyRunning()) {
        announceEnd()
    }
}

export function startAddressSearches(client: QueryClient, chains: readonly ChainId[]): void {
    if (!isAnyRunning()) {
        searchState.set(NO_SEARCHES)
    }
    for (const chain of chains) {
        if (searchState.get()[chain]?.status !== "running") {
            void runSearch(client, chain)
        }
    }
}

export function stopAddressSearch(chain: ChainId): void {
    attempt("Address search stop", () => ipc.stopAddressSearch(chain))
}
