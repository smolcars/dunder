import { Show, createMemo } from "solid-js";

import { QUIET_ZONE_MODULES, encodeQr, qrModulesToSvgPath } from "./qr.ts";

export interface QrCodeProps {
  readonly value: string;
  readonly label: string;
}

export function QrCode(props: QrCodeProps) {
  // The encoder refuses a text over its capacity (a very long public domain makes such an
  // LNURL). The login must still work then, through the text and the wallet link, so the
  // failure is turned into "no code" here instead of an error that takes the view down.
  const encoded = createMemo(() => {
    try {
      const qr = encodeQr(props.value);
      const total = qr.size + QUIET_ZONE_MODULES * 2;
      const path = qrModulesToSvgPath(qr.modules, QUIET_ZONE_MODULES);
      return { total, path };
    } catch {
      return null;
    }
  });

  return (
    <Show
      when={encoded()}
      fallback={
        <p class="muted" role="status">
          This login link is too long for a QR code. Copy it into the wallet, or open it in a
          wallet on this device.
        </p>
      }
    >
      {(code) => (
        <div class="qr-frame">
          <svg
            class="qr-svg"
            viewBox={`0 0 ${code().total} ${code().total}`}
            shape-rendering="crispEdges"
            role="img"
            aria-label={props.label}
          >
            <rect class="qr-bg" x="0" y="0" width={code().total} height={code().total} />
            <path class="qr-fg" d={code().path} />
          </svg>
        </div>
      )}
    </Show>
  );
}
