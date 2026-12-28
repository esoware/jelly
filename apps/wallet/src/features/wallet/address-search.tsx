import { useQueryClient } from "@tanstack/react-query"
import { useState } from "react"

import {
    INCOMPLETE_TEXT,
    NOTHING_FOUND_TEXT,
    addedText,
    startAddressSearches,
    stopAddressSearch,
    useAddressSearches,
} from "@/address-search.ts"
import type { AddressSearch } from "@/address-search.ts"
import { CreateAddressButton } from "@/features/wallet/address-dialogs.tsx"
import type { ChainId, SearchOutcome, SearchProgress } from "@/ipc/bindings.gen.ts"
import { chainMeta, chainName } from "@/lib/chain.ts"
import { useAddressCounts } from "@/query/address.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Checkbox } from "@/ui/checkbox.tsx"
import {
    Dialog,
    DialogBody,
    DialogClose,
    DialogDescription,
    DialogFooter,
    DialogHeader,
    DialogPopup,
    DialogTitle,
} from "@/ui/dialog.tsx"
import type { DialogStateProps } from "@/ui/dialog.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Row } from "@/ui/row.tsx"
import { Spinner } from "@/ui/spinner.tsx"
import { ChainLogo } from "@/widgets/logos.tsx"

function progressText({ checked, added }: SearchProgress): string {
    return `Checked ${String(checked)}, added ${String(added)}`
}

function outcomeText({ added, ending }: SearchOutcome): string {
    switch (ending) {
        case "finished": {
            return added === 0 ? NOTHING_FOUND_TEXT : addedText(added)
        }
        case "stopped": {
            return added === 0 ? "Search stopped." : `Search stopped. ${addedText(added)}`
        }
        case "incomplete": {
            return added === 0 ? INCOMPLETE_TEXT : `${addedText(added)} ${INCOMPLETE_TEXT}`
        }
    }
}

function countText(count: number | undefined): string | null {
    if (count === undefined) {
        return null
    }
    if (count === 0) {
        return "No address yet"
    }
    return count === 1 ? "1 address" : `${String(count)} addresses`
}

function statusText(search: AddressSearch | undefined, count: number | undefined): string | null {
    switch (search?.status) {
        case "running": {
            return progressText(search.progress)
        }
        case "ended": {
            return outcomeText(search.outcome)
        }
        case "failed": {
            return search.message
        }
        case undefined: {
            return countText(count)
        }
    }
}

interface SearchRowProps {
    chain: ChainId
    addressCount: number | undefined
    search: AddressSearch | undefined
    isChosen: boolean
    onChosenChange: (isChosen: boolean) => void
}

function SearchRow({ chain, addressCount, search, isChosen, onChosenChange }: SearchRowProps) {
    const isRunning = search?.status === "running"
    const canSearch = !chainMeta(chain).hasSubaddresses
    return (
        <Row size="sm" render={<label />}>
            <span className="flex size-4 shrink-0 items-center justify-center">
                {isRunning ? <Spinner size="sm" /> : null}
                {canSearch && !isRunning ? (
                    <Checkbox checked={isChosen} onCheckedChange={onChosenChange} />
                ) : null}
            </span>
            <ChainLogo chain={chain} />
            <span className="flex min-w-0 flex-1 flex-col">
                <span className="text-body">{chainName(chain)}</span>
                <span
                    data-status={search?.status}
                    className="text-caption text-fg-faint tabular-nums data-[status=failed]:text-danger"
                >
                    {statusText(search, addressCount)}
                </span>
            </span>
            {isRunning ? (
                <Button
                    size="sm"
                    variant="secondary"
                    onClick={() => {
                        stopAddressSearch(chain)
                    }}
                >
                    Stop
                </Button>
            ) : null}
            {addressCount === 0 && !isRunning ? <CreateAddressButton chain={chain} /> : null}
        </Row>
    )
}

interface AddressSearchDialogProps extends DialogStateProps {
    chains: readonly ChainId[]
}

export function AddressSearchDialog({ chains, ...dialog }: AddressSearchDialogProps) {
    const client = useQueryClient()
    const counts = useAddressCounts(chains)
    const searches = useAddressSearches()
    const [chosenChains, setChosenChains] = useState<readonly ChainId[]>(
        chains.length === 1 ? chains : [],
    )

    return (
        <Dialog {...dialog}>
            <DialogPopup size="lg">
                <DialogHeader>
                    <DialogTitle>Find used addresses</DialogTitle>
                    <DialogDescription>
                        {chains.length === 1
                            ? "Jelly looks for addresses that this seed phrase used in another wallet, and adds those it finds."
                            : "Choose the chains where you used this seed phrase before. Jelly looks for its addresses there and adds those it finds."}
                    </DialogDescription>
                </DialogHeader>
                <DialogBody>
                    <Callout tone="warn" heading="Servers can link your addresses">
                        This shows servers which addresses belong to the same wallet. To hide where
                        you connect from as well, set a proxy in Settings first.
                    </Callout>
                    <div className="-mx-2">
                        {chains.map((chain) => (
                            <SearchRow
                                key={chain}
                                chain={chain}
                                addressCount={counts[chain]}
                                search={searches[chain]}
                                isChosen={chosenChains.includes(chain)}
                                onChosenChange={(isChosen) => {
                                    const others = chosenChains.filter((entry) => entry !== chain)
                                    setChosenChains(isChosen ? [...others, chain] : others)
                                }}
                            />
                        ))}
                    </div>
                    <p className="text-caption text-fg-muted">
                        A search can take minutes. It goes on after you close this window, until the
                        wallet locks.
                    </p>
                </DialogBody>
                <DialogFooter>
                    <DialogClose render={<Button variant="secondary" />}>Close</DialogClose>
                    <Button
                        disabled={chosenChains.length === 0}
                        onClick={() => {
                            startAddressSearches(client, chosenChains)
                            setChosenChains([])
                        }}
                    >
                        {chosenChains.length > 1
                            ? `Search ${String(chosenChains.length)} chains`
                            : "Search"}
                    </Button>
                </DialogFooter>
            </DialogPopup>
        </Dialog>
    )
}

interface AddressSearchNoticeProps {
    chains: readonly ChainId[]
    onOpen: () => void
}

export function AddressSearchNotice({ chains, onOpen }: AddressSearchNoticeProps) {
    const counts = useAddressCounts(chains)
    const searches = useAddressSearches()
    const running = chains.flatMap((chain) => {
        const search = searches[chain]
        return search?.status === "running" ? [{ chain, progress: search.progress }] : []
    })
    const missingChains = chains.filter((chain) => counts[chain] === 0)
    const isRunning = running.length > 0
    if (!isRunning && missingChains.length === 0) {
        return null
    }

    const shownChains = isRunning ? running.map((entry) => entry.chain) : missingChains
    const place =
        shownChains.length === 1
            ? shownChains.map((chain) => chainName(chain)).join("")
            : `${String(shownChains.length)} chains`
    const total: SearchProgress = {
        checked: running.reduce((sum, entry) => sum + entry.progress.checked, 0),
        added: running.reduce((sum, entry) => sum + entry.progress.added, 0),
    }

    return (
        <Row render={<button type="button" />} onClick={onOpen}>
            <span className="flex size-8 shrink-0 items-center justify-center text-fg-muted">
                {isRunning ? <Spinner /> : <Icon name="search" className="size-icon-md" />}
            </span>
            <span className="flex min-w-0 flex-1 flex-col">
                <span className="truncate text-body">
                    {isRunning ? `Searching ${place}` : `No address on ${place}`}
                </span>
                <span className="truncate text-caption text-fg-faint tabular-nums">
                    {isRunning
                        ? progressText(total)
                        : missingChains.map((chain) => chainName(chain)).join(", ")}
                </span>
            </span>
            <Icon name="next" className="size-icon-sm shrink-0 text-fg-faint" />
        </Row>
    )
}
