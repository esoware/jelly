import { useQuery } from "@tanstack/react-query"
import { defaultRangeExtractor, useVirtualizer } from "@tanstack/react-virtual"
import { useCallback, useState } from "react"

import {
    CustomPathDialog,
    DeleteKeyDialog,
    GenerateKeyDialog,
    ImportKeyDialog,
    NewAddressDialog,
    RemoveAddressDialog,
} from "@/features/wallet/address-dialogs.tsx"
import type { AddressRecord, AssetId, BalanceRecord, ChainId } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import {
    SCRIPT_LABELS,
    chainMeta,
    chainName,
    describeKeySource,
    examplePath,
    explorerAddressUrl,
    hasScriptChoice,
    isStandaloneKey,
    keyHolders,
} from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { NONE, trimmedOrNull } from "@/lib/format.ts"
import { addressBalance, groupBalances } from "@/lib/portfolio.ts"
import type { AddressBalances } from "@/lib/portfolio.ts"
import { addressQueries } from "@/query/address.ts"
import { moneyQueries } from "@/query/money.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { txKeys } from "@/query/tx.ts"
import { Badge } from "@/ui/badge.tsx"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { Card } from "@/ui/card.tsx"
import { Collapsible, CollapsiblePanel, CollapsibleTrigger } from "@/ui/collapsible.tsx"
import {
    Dialog,
    DialogBody,
    DialogClose,
    DialogDescription,
    DialogFooter,
    DialogHeader,
    DialogPopup,
    DialogTitle,
    useDialogPayload,
} from "@/ui/dialog.tsx"
import type { DialogPayload, DialogStateProps } from "@/ui/dialog.tsx"
import { Icon } from "@/ui/icon.tsx"
import { Input } from "@/ui/input.tsx"
import { Menu, MenuGroup, MenuItem, MenuPopup, MenuTrigger } from "@/ui/menu.tsx"
import { MiddleTruncate } from "@/ui/middle-truncate.tsx"
import { Panel, PanelBody, PanelHeader } from "@/ui/panel.tsx"
import { Row, RowActions } from "@/ui/row.tsx"
import { SectionHeader } from "@/ui/section-header.tsx"
import { ExplorerActions } from "@/widgets/address.tsx"
import { CryptoAmount } from "@/widgets/amounts.tsx"
import { CopyButton, DetailList, MonoWithCopy } from "@/widgets/copyable.tsx"
import type { DetailRow } from "@/widgets/copyable.tsx"
import { ListStatus } from "@/widgets/list-status.tsx"
import { SecretRevealDialog } from "@/widgets/secret-reveal.tsx"

type AddressDialog =
    | { kind: "new" }
    | { kind: "path" }
    | { kind: "generate" }
    | { kind: "import" }
    | { kind: "details"; addressId: number }
    | { kind: "export"; addressId: number }
    | { kind: "remove"; addressId: number }
    | { kind: "delete-key"; addressId: number }

interface LabelFieldProps {
    row: AddressRecord
    onRename: (row: AddressRecord, draft: string) => void
}

function LabelField({ row, onRename }: LabelFieldProps) {
    const [draft, setDraft] = useState<string | null>(null)

    if (draft !== null) {
        return (
            <Input
                autoFocus
                size="sm"
                autoComplete="off"
                placeholder="Label"
                value={draft}
                onChange={(e) => {
                    setDraft(e.target.value)
                }}
                onClick={(e) => {
                    e.stopPropagation()
                }}
                onBlur={() => {
                    setDraft(null)
                    onRename(row, draft)
                }}
                onKeyDown={(e) => {
                    if (e.key === "Enter") {
                        e.currentTarget.blur()
                    }
                    if (e.key === "Escape") {
                        setDraft(null)
                    }
                }}
            />
        )
    }

    return (
        <button
            type="button"
            className="max-w-full truncate rounded-sm text-left transition-colors hover:text-fg"
            onClick={(e) => {
                e.stopPropagation()
                setDraft(row.label ?? "")
            }}
        >
            {row.label ?? <MiddleTruncate value={row.address} className="font-mono text-caption" />}
        </button>
    )
}

interface AddressMenuProps {
    row: AddressRecord
    isKeyShared: boolean
    onOpen: (dialog: AddressDialog) => void
}

function AddressMenu({ row, isKeyShared, onOpen }: AddressMenuProps) {
    const isStandalone = isStandaloneKey(row.source)
    return (
        <Menu>
            <MenuTrigger render={<Button variant="ghost" size="icon-xs" />}>
                <Icon name="more" />
            </MenuTrigger>
            <MenuPopup align="end">
                <MenuGroup>
                    <MenuItem
                        onClick={() => {
                            onOpen({ kind: "details", addressId: row.id })
                        }}
                    >
                        <Icon name="info" />
                        Details
                    </MenuItem>
                    {chainMeta(row.chain).hasSubaddresses ? null : (
                        <MenuItem
                            onClick={() => {
                                onOpen({ kind: "export", addressId: row.id })
                            }}
                        >
                            <Icon name="key" />
                            Export private key...
                        </MenuItem>
                    )}
                </MenuGroup>

                <MenuGroup>
                    {!isStandalone || isKeyShared ? (
                        <MenuItem
                            tone="danger"
                            onClick={() => {
                                onOpen({ kind: "remove", addressId: row.id })
                            }}
                        >
                            <Icon name="remove" />
                            Remove...
                        </MenuItem>
                    ) : null}
                    {isStandalone ? (
                        <MenuItem
                            tone="danger"
                            onClick={() => {
                                onOpen({ kind: "delete-key", addressId: row.id })
                            }}
                        >
                            <Icon name="destroy" />
                            Delete key...
                        </MenuItem>
                    ) : null}
                </MenuGroup>
            </MenuPopup>
        </Menu>
    )
}

interface AddressRowProps {
    row: AddressRecord
    balance: BalanceRecord | undefined
    isKeyShared: boolean
    onRename: (row: AddressRecord, draft: string) => void
    onOpen: (dialog: AddressDialog) => void
}

function AddressRow({ row, balance, isKeyShared, onRename, onOpen }: AddressRowProps) {
    return (
        <Row
            onActivate={() => {
                onOpen({ kind: "details", addressId: row.id })
            }}
        >
            <div className="flex min-w-0 flex-1 flex-col">
                <span className="flex min-w-0 items-center gap-2 text-body">
                    <LabelField row={row} onRename={onRename} />
                    {isStandaloneKey(row.source) ? <Badge>Standalone</Badge> : null}
                    <RowActions>
                        <CopyButton value={row.address} />
                        <AddressMenu row={row} isKeyShared={isKeyShared} onOpen={onOpen} />
                    </RowActions>
                </span>
                {row.label === null ? null : (
                    <MiddleTruncate
                        value={row.address}
                        className="font-mono text-caption text-fg-muted"
                    />
                )}
            </div>
            <div className="shrink-0 text-caption text-fg-muted">
                {balance === undefined ? null : (
                    <CryptoAmount amount={balance.amount} asset={balance.asset} isCompact />
                )}
            </div>
        </Row>
    )
}

const ROW_HEIGHT_PX = 36
const LABELED_ROW_HEIGHT_PX = 52
const OVERSCAN = 8

interface AddressRowsProps {
    rows: readonly AddressRecord[]
    balances: AddressBalances
    asset: AssetId
    scrollElement: HTMLElement | null
    onRename: (row: AddressRecord, draft: string) => void
    onOpen: (dialog: AddressDialog) => void
}

function AddressRows({ rows, balances, asset, scrollElement, onRename, onOpen }: AddressRowsProps) {
    const [lastFocusedId, setLastFocusedId] = useState<number | null>(null)
    const focusedIndex = rows.findIndex((row) => row.id === lastFocusedId)
    const itemKey = useCallback((index: number) => rows[index]?.id ?? index, [rows])
    // oxlint-disable-next-line react/incompatible-library -- The compiler skips this component, so itemKey is memoized by hand.
    const virtualizer = useVirtualizer({
        count: rows.length,
        getScrollElement: () => scrollElement,
        estimateSize: (index) =>
            (rows[index]?.label ?? null) === null ? ROW_HEIGHT_PX : LABELED_ROW_HEIGHT_PX,
        getItemKey: itemKey,
        overscan: OVERSCAN,
        rangeExtractor: (range) => {
            const tabStops = [0, focusedIndex - 1, focusedIndex, focusedIndex + 1, range.count - 1]
            const indexes = new Set([
                ...defaultRangeExtractor(range),
                ...tabStops.filter((index) => index >= 0 && index < range.count),
            ])
            return [...indexes].toSorted((a, b) => a - b)
        },
    })

    return (
        <div className="relative w-full" style={{ height: virtualizer.getTotalSize() }}>
            {virtualizer.getVirtualItems().map((item) => {
                const row = rows[item.index]
                if (row === undefined) {
                    return null
                }
                return (
                    <div
                        key={item.key}
                        data-index={item.index}
                        ref={virtualizer.measureElement}
                        className="absolute top-0 left-0 w-full"
                        style={{ transform: `translateY(${String(item.start)}px)` }}
                        onFocus={() => {
                            setLastFocusedId(row.id)
                        }}
                    >
                        <AddressRow
                            row={row}
                            balance={addressBalance(balances, row.id, asset)}
                            isKeyShared={keyHolders(rows, row).length > 1}
                            onRename={onRename}
                            onOpen={onOpen}
                        />
                    </div>
                )
            })}
        </div>
    )
}

interface AddAddressMenuProps {
    chain: ChainId
    onOpen: (dialog: AddressDialog) => void
}

function AddAddressMenu({ chain, onOpen }: AddAddressMenuProps) {
    const { hasSubaddresses, canHoldStandaloneKeys } = chainMeta(chain)
    return (
        <Menu>
            <MenuTrigger render={<Button variant="ghost" size="icon-sm" />}>
                <Icon name="add" />
            </MenuTrigger>
            <MenuPopup align="end">
                <MenuGroup label="From seed phrase">
                    <MenuItem
                        onClick={() => {
                            onOpen({ kind: "new" })
                        }}
                    >
                        <Icon name="add" />
                        {hasSubaddresses ? "New subaddress..." : "New address..."}
                    </MenuItem>
                    {hasSubaddresses ? null : (
                        <MenuItem
                            onClick={() => {
                                onOpen({ kind: "path" })
                            }}
                        >
                            <Icon name="phrase" />
                            Address at a custom path...
                        </MenuItem>
                    )}
                </MenuGroup>

                {canHoldStandaloneKeys ? (
                    <MenuGroup label="Standalone key">
                        <MenuItem
                            onClick={() => {
                                onOpen({ kind: "generate" })
                            }}
                        >
                            <Icon name="key" />
                            Generate key...
                        </MenuItem>
                        <MenuItem
                            onClick={() => {
                                onOpen({ kind: "import" })
                            }}
                        >
                            <Icon name="entropy" />
                            Import key...
                        </MenuItem>
                    </MenuGroup>
                ) : null}
            </MenuPopup>
        </Menu>
    )
}

const UNSUPPORTED_XPUB =
    "This address has no account xpub. Xpubs are unavailable for Solana, TON, Monero, standalone keys, and paths without a hardened account prefix."

const XPUB_CAVEAT =
    "An xpub reveals all addresses derived from it. Share it only with people or services you trust. Together with the private key of any one address, it can spend from all of them."

interface XpubCardProps {
    addressId: number
    derivedPath: string | null
}

function XpubCard({ addressId, derivedPath }: XpubCardProps) {
    const [shouldFetchXpub, setShouldFetchXpub] = useState(false)
    const [path, setPath] = useState("")
    const [lookupPath, setLookupPath] = useState<string | null>(null)

    const xpub = useQuery(addressQueries.xpubFor(shouldFetchXpub ? addressId : null))
    const lookup = useQuery(addressQueries.xpubAt(lookupPath))
    const trimmedPath = trimmedOrNull(path)

    const xpubValue = xpub.data ?? null
    const isUnsupported = xpub.isSuccess && xpubValue === null

    return (
        <Card className="space-y-2 p-3">
            <SectionHeader
                level="subsection"
                title="Account xpub"
                description="Use this extended public key to watch the account without its private keys."
                actions={
                    <Button
                        size="sm"
                        variant="secondary"
                        isLoading={xpub.isFetching}
                        onClick={() => {
                            if (shouldFetchXpub) {
                                void xpub.refetch()
                            } else {
                                setShouldFetchXpub(true)
                            }
                        }}
                    >
                        Fetch
                    </Button>
                }
            />

            {xpubValue === null ? null : (
                <div className="rounded-md bg-surface p-2">
                    <MonoWithCopy value={xpubValue} />
                </div>
            )}

            {isUnsupported ? (
                <p className="text-caption text-fg-muted">{UNSUPPORTED_XPUB}</p>
            ) : null}
            {xpub.error === null ? null : (
                <Callout tone="danger" heading="Could not fetch the public key">
                    {describeFailure(xpub.error)}
                </Callout>
            )}

            {derivedPath === null ? null : (
                <Collapsible>
                    <CollapsibleTrigger>Fetch an xpub at any path</CollapsibleTrigger>
                    <CollapsiblePanel className="space-y-2 pt-2">
                        <div className="flex gap-2">
                            <Input
                                isMono
                                size="sm"
                                autoComplete="off"
                                placeholder={derivedPath}
                                value={path}
                                onChange={(e) => {
                                    setPath(e.target.value)
                                }}
                            />
                            <Button
                                size="sm"
                                variant="secondary"
                                isLoading={lookup.isFetching}
                                onClick={() => {
                                    if (trimmedPath !== null && trimmedPath === lookupPath) {
                                        void lookup.refetch()
                                    } else {
                                        setLookupPath(trimmedPath)
                                    }
                                }}
                            >
                                Fetch
                            </Button>
                        </div>

                        {lookup.data === undefined ? null : (
                            <div className="rounded-md bg-surface p-2">
                                <MonoWithCopy value={lookup.data} />
                            </div>
                        )}
                        {lookup.error === null ? null : (
                            <Callout tone="danger" heading="Could not fetch the public key">
                                {describeFailure(lookup.error)}
                            </Callout>
                        )}
                    </CollapsiblePanel>
                </Collapsible>
            )}

            <p className="text-caption text-fg-faint">{XPUB_CAVEAT}</p>
        </Card>
    )
}

interface AddressDetailsProps {
    address: AddressRecord
}

function AddressDetails({ address }: AddressDetailsProps) {
    const explorer = explorerAddressUrl(address.chain, address.address)
    const derivedPath = address.source.kind === "derived" ? address.source.path : null
    const { hasSubaddresses } = chainMeta(address.chain)
    const keySource = describeKeySource(address.source)
    const items: readonly DetailRow[] = [
        { label: "Chain", value: chainName(address.chain) },
        {
            label: "Key source",
            value: hasSubaddresses
                ? `${examplePath(address.chain)} (SLIP-10 ed25519), ${keySource}`
                : keySource,
        },
        ...(address.scriptKind === null || !hasScriptChoice(address.chain)
            ? []
            : [{ label: "Address type", value: SCRIPT_LABELS[address.scriptKind] }]),
        {
            label: "Derivation index",
            value: address.derivationIndex === null ? NONE : String(address.derivationIndex),
        },
        { label: "Label", value: address.label ?? NONE },
    ]

    return (
        <>
            <DetailList items={items} />
            {hasSubaddresses ? (
                <p className="text-caption text-fg-muted">
                    Most other wallets open a different Monero account from your seed phrase. They
                    need the 25-word Monero seed, which you can export in Security settings.
                </p>
            ) : null}
            {explorer === null ? null : (
                <div className="flex gap-2">
                    <ExplorerActions
                        url={explorer}
                        onOpen={() => ipc.openAddressExplorer(address.chain, address.address)}
                    />
                </div>
            )}
            <XpubCard addressId={address.id} derivedPath={derivedPath} />
        </>
    )
}

interface AddressDetailsDialogProps extends DialogStateProps {
    address: AddressRecord
}

function AddressDetailsDialog({ address, ...dialog }: AddressDetailsDialogProps) {
    return (
        <Dialog {...dialog}>
            <DialogPopup size="lg">
                <DialogHeader>
                    <DialogTitle>Address details</DialogTitle>
                    <DialogDescription render={<div />}>
                        <MonoWithCopy value={address.address} />
                    </DialogDescription>
                </DialogHeader>

                <DialogBody>
                    <AddressDetails address={address} />
                </DialogBody>

                <DialogFooter>
                    <DialogClose render={<Button variant="secondary" />}>Close</DialogClose>
                </DialogFooter>
            </DialogPopup>
        </Dialog>
    )
}

const EXPORT_WARNING =
    "Anyone with this private key can spend the funds at this address. With the account xpub too, they can spend from the whole account."

interface AddressDialogsProps {
    chain: ChainId
    rows: readonly AddressRecord[]
    dialog: DialogPayload<AddressDialog>
}

function AddressDialogs({ chain, rows, dialog }: AddressDialogsProps) {
    switch (dialog.payload?.kind) {
        case "new": {
            return <NewAddressDialog {...dialog.props} chain={chain} />
        }
        case "path": {
            return <CustomPathDialog {...dialog.props} chain={chain} />
        }
        case "generate": {
            return <GenerateKeyDialog {...dialog.props} chain={chain} />
        }
        case "import": {
            return <ImportKeyDialog {...dialog.props} chain={chain} />
        }
        case "details": {
            const { addressId } = dialog.payload
            const address = rows.find((entry) => entry.id === addressId)
            return address === undefined ? null : (
                <AddressDetailsDialog {...dialog.props} address={address} />
            )
        }
        case "export": {
            const { addressId } = dialog.payload
            const kind = rows.find((entry) => entry.id === addressId)?.scriptKind ?? null
            return (
                <SecretRevealDialog
                    {...dialog.props}
                    title="Export private key"
                    warning={EXPORT_WARNING}
                    note={
                        kind === null || !hasScriptChoice(chain)
                            ? undefined
                            : `Choose the address type ${SCRIPT_LABELS[kind]} when you import this key.`
                    }
                    fetchSecret={(password) => ipc.exportPrivateKey(addressId, password)}
                />
            )
        }
        case "remove": {
            const { addressId } = dialog.payload
            const row = rows.find((entry) => entry.id === addressId)
            return row === undefined ? null : <RemoveAddressDialog {...dialog.props} row={row} />
        }
        case "delete-key": {
            return (
                <DeleteKeyDialog
                    {...dialog.props}
                    chain={chain}
                    rows={rows}
                    addressId={dialog.payload.addressId}
                />
            )
        }
        case undefined: {
            return null
        }
    }
}

const SKELETON_ROWS = 4

interface LabelChange {
    addressId: number
    label: string | null
}

interface AddressesPanelProps {
    chain: ChainId
    asset: AssetId
}

export function AddressesPanel({ chain, asset }: AddressesPanelProps) {
    const addresses = useQuery(addressQueries.list(chain))
    const balances = useQuery(moneyQueries.balances())
    const { mutate: saveLabel } = useIpcMutation<null, LabelChange>({
        mutationFn: (variables) => ipc.setAddressLabel(variables.addressId, variables.label),
        errorTitle: "Could not save the label",
        invalidates: [addressQueries.list(chain).queryKey, txKeys.root],
        optimistic: (client, variables) => {
            client.setQueryData(addressQueries.list(chain).queryKey, (current) =>
                current?.map((row) =>
                    row.id === variables.addressId ? { ...row, label: variables.label } : row,
                ),
            )
        },
    })
    const dialog = useDialogPayload<AddressDialog>()
    const { show: showDialog } = dialog
    const [scrollArea, setScrollArea] = useState<HTMLDivElement | null>(null)
    const rows = addresses.data ?? []
    const addressBalances = groupBalances(balances.data ?? [])

    function handleRename(row: AddressRecord, draft: string): void {
        const label = trimmedOrNull(draft)
        if (label === row.label) {
            return
        }
        saveLabel({ addressId: row.id, label })
    }

    return (
        <Panel className="flex-1">
            <PanelHeader
                title="Addresses"
                count={rows.length}
                actions={<AddAddressMenu chain={chain} onOpen={showDialog} />}
            />

            <PanelBody ref={setScrollArea}>
                <ListStatus
                    state={addresses}
                    isEmpty={rows.length === 0}
                    errorTitle="Could not load the addresses"
                    emptyTitle="No addresses yet"
                    emptyDescription={
                        chainMeta(chain).canHoldStandaloneKeys
                            ? "Derive one from your seed phrase, or add a standalone key."
                            : "Derive one from your seed phrase."
                    }
                    skeletonRowCount={SKELETON_ROWS}
                    isCompact
                >
                    <AddressRows
                        rows={rows}
                        balances={addressBalances}
                        asset={asset}
                        scrollElement={scrollArea}
                        onRename={handleRename}
                        onOpen={showDialog}
                    />
                </ListStatus>
            </PanelBody>

            <AddressDialogs key={dialog.key} chain={chain} rows={rows} dialog={dialog} />
        </Panel>
    )
}
