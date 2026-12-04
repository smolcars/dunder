import { createMemo } from "solid-js";

import { QUIET_ZONE_MODULES, encodeQr, qrModulesToSvgPath } from "./qr.ts";

export interface QrCodeProps {
  readonly value: string;
  readonly label: string;
}

export function QrCode(props: QrCodeProps) {
  const encoded = createMemo(() => {
    const qr = encodeQr(props.value);
    const total = qr.size + QUIET_ZONE_MODULES * 2;
    const path = qrModulesToSvgPath(qr.modules, QUIET_ZONE_MODULES);
    return { total, path };
  });

  return (
    <div class="qr-frame">
      <svg
        class="qr-svg"
        viewBox={`0 0 ${encoded().total} ${encoded().total}`}
        shape-rendering="crispEdges"
        role="img"
        aria-label={props.label}
      >
        <rect
          class="qr-bg"
          x="0"
          y="0"
          width={encoded().total}
          height={encoded().total}
        />
        <path class="qr-fg" d={encoded().path} />
      </svg>
    </div>
  );
}
