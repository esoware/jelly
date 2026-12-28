import { useQuery } from "@tanstack/react-query"
import { useState } from "react"

import {
    CustomPathDialog,
    DeleteKeyDialog,
    GenerateKeyDialog,
    ImportKeyDialog,
    NewAddressDialog,
    RemoveAddressDialog,
} from "@/features/wallet/address-dialogs.tsx"
import { SignMessageDialog } from "@/features/wallet/sign-message.tsx"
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
    unlabeledName,
} from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { NONE, trimmedOrNull } from "@/lib/format.ts"
import { addressBalance } from "@/lib/portfolio.ts"
import { addressKeys, addressQueries } from "@/query/address.ts"
import { moneyQueries } from "@/query/money.ts"
import { useIpcMutation } from "@/query/mutation.ts"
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
    | { kind: "sign"; addressId: number }
    | { kind: "export"; addressId: number }
    | { kind: "remove"; addressId: number }
    | { kind: "delete-key"; addressId: number }

interface LabelFieldProps {
    label: string | null
    fallback: string
    onCommit: (draft: string) => void
}

function LabelField({ label, fallback, onCommit }: LabelFieldProps) {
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
                    onCommit(draft)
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
                setDraft(label ?? "")
            }}
        >
            {label ?? <span className="text-fg-faint">{fallback}</span>}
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
    const { hasSubaddresses, canSignMessages } = chainMeta(row.chain)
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
                    {canSignMessages && row.scriptKind !== "p2tr" ? (
                        <MenuItem
                            onClick={() => {
                                onOpen({ kind: "sign", addressId: row.id })
                            }}
                        >
                            <Icon name="rename" />
                            Sign message...
                        </MenuItem>
                    ) : null}
                    {hasSubaddresses ? null : (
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
    onRename: (draft: string) => void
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
                    <LabelField
                        label={row.label}
                        fallback={unlabeledName(row)}
                        onCommit={onRename}
                    />
                    {isStandaloneKey(row.source) && row.label !== null ? (
                        <Badge>Standalone</Badge>
                    ) : null}
                    <RowActions>
                        <CopyButton value={row.address} />
                        <AddressMenu row={row} isKeyShared={isKeyShared} onOpen={onOpen} />
                    </RowActions>
                </span>
                <MiddleTruncate
                    value={row.address}
                    className="font-mono text-caption text-fg-muted"
                />
            </div>
            <div className="shrink-0 text-caption text-fg-muted">
                {balance === undefined ? null : (
                    <CryptoAmount amount={balance.amount} asset={balance.asset} isCompact />
                )}
            </div>
        </Row>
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

const UNSUPPORTED_ACCOUNT_KEY =
    "This address has no account key. Account keys are unavailable for Solana, TON, Monero, standalone keys, and paths without a hardened account prefix."

const ACCOUNT_KEY_CAVEAT =
    "An account key reveals all addresses derived from it. Share it only with people or services you trust. Together with the private key of any one address, it can spend from every address in this account."

const TAPROOT_DESCRIPTOR_PREFIX = "tr("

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
                title="Account key"
                description="Use this public key to watch the account in another wallet without its private keys."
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

            {xpubValue?.startsWith(TAPROOT_DESCRIPTOR_PREFIX) === true ? (
                <p className="text-caption text-fg-muted">
                    Import this descriptor in a wallet that supports taproot.
                </p>
            ) : null}

            {isUnsupported ? (
                <p className="text-caption text-fg-muted">{UNSUPPORTED_ACCOUNT_KEY}</p>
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

            <p className="text-caption text-fg-faint">{ACCOUNT_KEY_CAVEAT}</p>
        </Card>
    )
}

function keySourceText(address: AddressRecord): string {
    const source = describeKeySource(address.source)
    return address.source.kind === "subaddress"
        ? `${examplePath(address.chain)} (SLIP-10 ed25519), ${source}`
        : source
}

interface AddressDetailsProps {
    address: AddressRecord
}

function AddressDetails({ address }: AddressDetailsProps) {
    const explorer = explorerAddressUrl(address.chain, address.address)
    const derivedPath = address.source.kind === "derived" ? address.source.path : null
    const items: readonly DetailRow[] = [
        { label: "Chain", value: chainName(address.chain) },
        { label: "Key source", value: keySourceText(address) },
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
            {address.chain === "monero" ? (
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
    "Anyone with this private key can spend the funds at this address. Keep it private."

const ACCOUNT_WARNING =
    "Together with the account key, this private key can spend from every address in this account."

function exportWarning(row: AddressRecord | undefined): string {
    return row?.source.kind === "derived" && chainMeta(row.chain).hasAccountKey
        ? `${EXPORT_WARNING} ${ACCOUNT_WARNING}`
        : EXPORT_WARNING
}

interface ExportedKeyDetailsProps {
    row: AddressRecord
}

function ExportedKeyDetails({ row }: ExportedKeyDetailsProps) {
    if (row.scriptKind === null || !hasScriptChoice(row.chain)) {
        return null
    }
    return (
        <>
            <DetailList
                items={[
                    { label: "Address", value: row.address },
                    { label: "Address type", value: SCRIPT_LABELS[row.scriptKind] },
                ]}
            />
            <p className="text-caption text-fg-muted">
                Choose this address type when you import the key.
            </p>
        </>
    )
}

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
        case "sign": {
            const { addressId } = dialog.payload
            const row = rows.find((entry) => entry.id === addressId)
            return row === undefined ? null : <SignMessageDialog {...dialog.props} row={row} />
        }
        case "export": {
            const { addressId } = dialog.payload
            const row = rows.find((entry) => entry.id === addressId)
            return (
                <SecretRevealDialog
                    {...dialog.props}
                    title="Export private key"
                    warning={exportWarning(row)}
                    details={row === undefined ? null : <ExportedKeyDetails row={row} />}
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
    const setLabel = useIpcMutation<null, LabelChange>({
        mutationFn: (variables) => ipc.setAddressLabel(variables.addressId, variables.label),
        errorTitle: "Could not save the label",
        invalidates: [addressKeys.root],
        optimistic: (client, variables) => {
            client.setQueryData(addressQueries.list(chain).queryKey, (current) =>
                current?.map((row) =>
                    row.id === variables.addressId ? { ...row, label: variables.label } : row,
                ),
            )
        },
    })
    const dialog = useDialogPayload<AddressDialog>()
    const rows = addresses.data ?? []

    function handleRename(row: AddressRecord, draft: string): void {
        const label = trimmedOrNull(draft)
        if (label === row.label) {
            return
        }
        setLabel.mutate({ addressId: row.id, label })
    }

    return (
        <Panel className="flex-1">
            <PanelHeader
                title="Addresses"
                count={rows.length}
                actions={
                    <AddAddressMenu
                        chain={chain}
                        onOpen={(next) => {
                            dialog.show(next)
                        }}
                    />
                }
            />

            <PanelBody>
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
                    {rows.map((row) => (
                        <AddressRow
                            key={row.id}
                            row={row}
                            balance={addressBalance(balances.data ?? [], row.id, asset)}
                            isKeyShared={keyHolders(rows, row).length > 1}
                            onRename={(draft) => {
                                handleRename(row, draft)
                            }}
                            onOpen={(next) => {
                                dialog.show(next)
                            }}
                        />
                    ))}
                </ListStatus>
            </PanelBody>

            <AddressDialogs key={dialog.key} chain={chain} rows={rows} dialog={dialog} />
        </Panel>
    )
}
