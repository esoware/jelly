import { queryOptions, skipToken } from "@tanstack/react-query"

import type { Amount, ChainId, DerivationPath } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"

const VALIDATION_GC_MS = 30_000

export const addressKeys = {
    root: ["addresses"] as const,
}

export const addressQueries = {
    list: (chain: ChainId) =>
        queryOptions({
            queryKey: [...addressKeys.root, "list", chain] as const,
            queryFn: () => ipc.listAddresses(chain),
        }),

    xpubFor: (addressId: number | null) =>
        queryOptions({
            queryKey: [...addressKeys.root, "xpub", "address", addressId] as const,
            queryFn: addressId === null ? skipToken : () => ipc.getXpubForAddress(addressId),
            retry: false,
        }),

    xpubAt: (path: DerivationPath | null) =>
        queryOptions({
            queryKey: [...addressKeys.root, "xpub", "path", path] as const,
            queryFn: path === null ? skipToken : () => ipc.getXpub(path),
            retry: false,
        }),

    paymentLink: (chain: ChainId, address: string, amount: Amount | null) =>
        queryOptions({
            queryKey: ["payment-link", chain, address, amount] as const,
            queryFn:
                amount === null ? skipToken : () => ipc.writePaymentLink(chain, address, amount),
            retry: false,
            gcTime: VALIDATION_GC_MS,
        }),

    validate: (chain: ChainId, address: string) =>
        queryOptions({
            queryKey: ["address-validation", chain, address] as const,
            queryFn:
                address.trim() === "" ? skipToken : () => ipc.readPaymentRequest(chain, address),
            retry: false,
            gcTime: VALIDATION_GC_MS,
        }),
}
