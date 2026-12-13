import { queryOptions } from "@tanstack/react-query"

import type { ContactRecord } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"

const NAME_ORDER = new Intl.Collator(undefined, { sensitivity: "base", numeric: true })

export const contactKeys = {
    root: ["contacts"] as const,
}

export const contactQueries = {
    all: () =>
        queryOptions({
            queryKey: contactKeys.root,
            queryFn: async (): Promise<ContactRecord[]> => {
                const rows = await ipc.listContacts()
                return rows.toSorted((a, b) => NAME_ORDER.compare(a.name, b.name))
            },
        }),
}
