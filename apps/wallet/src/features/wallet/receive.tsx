import { useQuery } from "@tanstack/react-query"
import { QRCodeSVG } from "qrcode.react"
import { useState } from "react"

import type { AssetId, ChainId, ScriptKind } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { toBaseUnits } from "@/lib/amount.ts"
import {
    assetDecimals,
    assetLabel,
    assetSymbol,
    chainMeta,
    chainName,
    nativeAsset,
} from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { addressQueries } from "@/query/address.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { txPageQuery, txQueries } from "@/query/tx.ts"
import { Button } from "@/ui/button.tsx"
import { Card } from "@/ui/card.tsx"
import {
    Dialog,
    DialogBody,
    DialogDescription,
    DialogHeader,
    DialogPopup,
    DialogTitle,
} from "@/ui/dialog.tsx"
import { Field } from "@/ui/field.tsx"
import { Input } from "@/ui/input.tsx"
import { Mono } from "@/ui/mono.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { AddressOption } from "@/widgets/address.tsx"
import { CopyButton } from "@/widgets/copyable.tsx"
import { ListStatus } from "@/widgets/list-status.tsx"

const QR_MARGIN_MODULES = 4

function receiveHint(chain: ChainId): string {
    if (chain === "xrp") {
        return "Send only XRP on the XRP Ledger mainnet. Jelly does not require a destination tag. A new account needs enough XRP to cover the network reserve."
    }
    return chainMeta(chain).hasTokens
        ? `Send only on ${chainName(chain)}.`
        : `Send only ${assetSymbol(nativeAsset(chain))} on ${chainName(chain)}. Jelly does not show other assets.`
}

interface ReceiveBodyProps {
    chain: ChainId
    asset: AssetId
}

function ReceiveBody({ chain, asset }: ReceiveBodyProps) {
    const addresses = useQuery(addressQueries.list(chain))
    const [chosenId, setChosenId] = useState<number | null>(null)

    const addressRows = addresses.data ?? []
    const selected = addressRows.find((row) => row.id === chosenId) ?? addressRows.at(0) ?? null

    const { canPoolSources, hasPaymentLinks, hasSubaddresses } = chainMeta(chain)
    const payments = useQuery({
        ...txQueries.page(txPageQuery({ chain, addressId: selected?.id ?? null })),
        enabled: selected !== null && (canPoolSources || hasSubaddresses),
    })
    const add = useIpcMutation<number, ScriptKind | null>({
        mutationFn: (script) => ipc.addAddress(chain, script, null),
        errorTitle: "Could not add the address",
        invalidates: [addressQueries.list(chain).queryKey],
        onDone: setChosenId,
    })

    const [amountText, setAmountText] = useState("")
    const amount = toBaseUnits(amountText, assetDecimals(asset))
    const address = selected?.address ?? ""
    const link = useQuery(
        addressQueries.paymentLink(chain, address, amount.isOk ? amount.value : null),
    )
    const shared = link.data ?? address
    const linkError = link.error === null ? null : describeFailure(link.error)
    const newAddressButton = (
        <Button
            variant="secondary"
            size="sm"
            isLoading={add.isPending}
            onClick={() => {
                add.mutate(selected?.scriptKind ?? null)
            }}
        >
            {hasSubaddresses ? "New subaddress" : "New address"}
        </Button>
    )

    return (
        <ListStatus
            state={addresses}
            isEmpty={selected === null}
            isCompact
            errorTitle="Could not load the addresses"
            emptyTitle="No receiving address"
            emptyDescription="Create one to see its QR code."
            emptyAction={newAddressButton}
            skeletonRowCount={1}
            skeletonClassName="h-40 w-full"
        >
            {selected === null ? null : (
                <div className="flex items-start gap-4">
                    <div className="shrink-0 overflow-hidden rounded-lg bg-qr-ground">
                        <QRCodeSVG
                            value={shared}
                            level="M"
                            marginSize={QR_MARGIN_MODULES}
                            fgColor="var(--color-qr-ink)"
                            bgColor="var(--color-qr-ground)"
                            className="size-41"
                        />
                    </div>

                    <div className="min-w-0 flex-1 space-y-3">
                        <Field label="Receiving address" hint={receiveHint(chain)}>
                            <Select
                                value={String(selected.id)}
                                onValueChange={(next) => {
                                    setChosenId(Number(next))
                                }}
                            >
                                <SelectTrigger className="w-full">
                                    <AddressOption row={selected} />
                                </SelectTrigger>
                                <SelectPopup shouldMatchAnchor>
                                    {addressRows.map((row) => (
                                        <SelectItem key={row.id} value={String(row.id)}>
                                            <AddressOption row={row} />
                                        </SelectItem>
                                    ))}
                                </SelectPopup>
                            </Select>
                        </Field>

                        <Card className="flex items-start gap-2 p-2">
                            <Mono value={shared} className="min-w-0 flex-1 py-1" />
                            <CopyButton value={shared} size="icon-sm" />
                        </Card>

                        {hasPaymentLinks && asset.kind === "native" ? (
                            <Field
                                label="Optional amount"
                                error={amount.isOk || amountText === "" ? linkError : amount.error}
                                hint="Turns the address above into a payment link that asks for it."
                            >
                                <Input
                                    isMono
                                    inputMode="decimal"
                                    autoComplete="off"
                                    placeholder="0"
                                    suffix={` ${assetSymbol(asset)}`}
                                    value={amountText}
                                    onChange={(e) => {
                                        setAmountText(e.target.value)
                                    }}
                                />
                            </Field>
                        ) : null}

                        {payments.data === undefined || payments.data.rows.length === 0 ? null : (
                            <div className="flex items-center justify-between gap-2">
                                <p className="text-caption text-fg-muted">
                                    This address has been used. A new one keeps your payments apart.
                                </p>
                                {newAddressButton}
                            </div>
                        )}
                    </div>
                </div>
            )}
        </ListStatus>
    )
}

interface ReceiveDialogProps {
    chain: ChainId
    asset: AssetId
    open: boolean
    onOpenChange: (open: boolean) => void
}

export function ReceiveDialog({ chain, asset, open, onOpenChange }: ReceiveDialogProps) {
    return (
        <Dialog open={open} onOpenChange={onOpenChange}>
            <DialogPopup>
                <DialogHeader>
                    <DialogTitle>{`Receive ${assetLabel(asset)}`}</DialogTitle>
                    <DialogDescription>
                        {chain === "zcash"
                            ? "Share this transparent Zcash address or QR code. Payments are public. Do not send mining rewards directly to this address."
                            : `Share your address or QR code to receive on ${chainName(chain)}.`}
                    </DialogDescription>
                </DialogHeader>
                <DialogBody hasFooter={false}>
                    <ReceiveBody chain={chain} asset={asset} />
                </DialogBody>
            </DialogPopup>
        </Dialog>
    )
}
