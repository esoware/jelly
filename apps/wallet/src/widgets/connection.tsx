import { useQuery } from "@tanstack/react-query"

import type { ProxySetting } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { describeFailure } from "@/lib/failure.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { settingKeys, settingQueries } from "@/query/setting.ts"
import { Callout } from "@/ui/callout.tsx"
import { Dialog, DialogBody, DialogHeader, DialogPopup, DialogTitle } from "@/ui/dialog.tsx"
import { Skeleton } from "@/ui/skeleton.tsx"
import { ProxyEditor } from "@/widgets/proxy-editor.tsx"

export function ConnectionForm() {
    const settings = useQuery(settingQueries.all())
    const save = useIpcMutation<null, ProxySetting | null>({
        mutationFn: ipc.setProxy,
        invalidates: [settingKeys.root],
        successToast: "Proxy settings saved",
        errorTitle: "Could not save the proxy settings",
    })

    if (settings.data === undefined) {
        return settings.error === null ? (
            <Skeleton className="h-32" />
        ) : (
            <Callout tone="danger" heading="Could not load the settings">
                {describeFailure(settings.error)}
            </Callout>
        )
    }

    const { proxy } = settings.data
    return (
        <ProxyEditor
            key={JSON.stringify(proxy)}
            proxy={proxy}
            onSave={(next) => {
                save.mutate(next)
            }}
            isPending={save.isPending}
        />
    )
}

interface ConnectionDialogProps {
    open: boolean
    onOpenChange: (open: boolean) => void
}

export function ConnectionDialog({ open, onOpenChange }: ConnectionDialogProps) {
    return (
        <Dialog open={open} onOpenChange={onOpenChange}>
            <DialogPopup size="lg">
                <DialogHeader>
                    <DialogTitle>Network settings</DialogTitle>
                </DialogHeader>
                <DialogBody hasFooter={false}>
                    <ConnectionForm />
                </DialogBody>
            </DialogPopup>
        </Dialog>
    )
}
