import type { AddressRecord } from "@/ipc/bindings.gen.ts"
import { copyToClipboard } from "@/ipc/client.ts"
import { unlabeledName } from "@/lib/chain.ts"
import { appendClassName } from "@/lib/class-name.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Icon } from "@/ui/icon.tsx"
import { MiddleTruncate } from "@/ui/middle-truncate.tsx"
import { notify } from "@/ui/toast.tsx"

interface AddressOptionProps {
    row: AddressRecord
    hasTooltip?: boolean | undefined
    className?: string | undefined
}

export function AddressOption({ row, hasTooltip = false, className }: AddressOptionProps) {
    return (
        <span className={appendClassName("flex min-w-0 gap-1", className)}>
            <span
                className={`max-w-1/2 shrink-0 truncate ${row.label === null ? "text-fg-faint" : ""}`}
            >
                {row.label ?? unlabeledName(row)}
            </span>
            <MiddleTruncate value={row.address} hasTooltip={hasTooltip} />
        </span>
    )
}

const LISTED_ADDRESSES = 3

interface AddressListProps {
    addresses: readonly string[]
    hasTooltip?: boolean | undefined
    className?: string | undefined
}

export function AddressList({ addresses, hasTooltip, className }: AddressListProps) {
    const listedAddresses = addresses.slice(0, LISTED_ADDRESSES)
    const hiddenCount = addresses.length - listedAddresses.length
    return (
        <span className={appendClassName("flex min-w-0 gap-1", className)}>
            {listedAddresses.map((address, i) => (
                <span key={address} className="flex min-w-0">
                    <MiddleTruncate value={address} hasTooltip={hasTooltip} />
                    {i < listedAddresses.length - 1 ? <span className="shrink-0">,</span> : null}
                </span>
            ))}
            {hiddenCount > 0 ? (
                <span className="shrink-0">{`and ${String(hiddenCount)} more`}</span>
            ) : null}
        </span>
    )
}

interface ControlNoticeProps {
    rows: readonly AddressRecord[]
}

export function ControlNotice({ rows }: ControlNoticeProps) {
    const sharedRows = rows.filter((row) => row.control === "shared")
    const lostRows = rows.filter((row) => row.control === "lost")

    function placeOf(affected: readonly AddressRecord[]): string {
        const [first] = affected
        if (first === undefined || rows.length === 1) {
            return "this address"
        }
        return affected.length === 1
            ? (first.label ?? unlabeledName(first))
            : `${String(affected.length)} of your addresses`
    }

    return (
        <>
            {lostRows.length === 0 ? null : (
                <Callout tone="warn" heading="This wallet cannot spend here">
                    {`This wallet's key cannot move the coins at ${placeOf(lostRows)}. Do not receive there.`}
                </Callout>
            )}
            {sharedRows.length === 0 ? null : (
                <Callout heading="Not only this wallet can spend here">
                    {`Another key or a contract can also move the coins at ${placeOf(sharedRows)}. Receive there only if you set that up.`}
                </Callout>
            )}
        </>
    )
}

interface ExplorerActionsProps {
    url: string
    onOpen: () => Promise<null>
}

export function ExplorerActions({ url, onOpen }: ExplorerActionsProps) {
    const openExplorer = useIpcMutation({
        mutationFn: onOpen,
        errorTitle: "Could not open the browser",
    })

    async function copy(): Promise<void> {
        if (await copyToClipboard(url)) {
            notify.success("Copied the explorer link")
        } else {
            notify.warning("Could not copy the explorer link")
        }
    }

    return (
        <>
            <Button
                size="sm"
                variant="secondary"
                onClick={() => {
                    void copy()
                }}
            >
                <Icon name="copy" />
                Explorer link
            </Button>
            <Button
                size="sm"
                variant="secondary"
                isLoading={openExplorer.isPending}
                onClick={() => {
                    openExplorer.mutate()
                }}
            >
                <Icon name="external" />
                Open in explorer
            </Button>
        </>
    )
}
