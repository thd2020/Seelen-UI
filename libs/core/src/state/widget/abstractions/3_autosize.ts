import { Alignment } from "@seelen-ui/types";
import { Mutex } from "../../../utils/async.ts";
import { adjustPositionByPlacement, fitIntoMonitor } from "../positioning.ts";
import { Widget_2 } from "./2_triggering.ts";

export class OptimisiticFrame {
  x: number = 0;
  y: number = 0;
  width: number = 0;
  height: number = 0;

  init(widget: Widget_2): void {
    const { x, y, width, height } = widget.frame;

    this.width = width;
    this.height = height;
    this.x = x;
    this.y = y;

    widget.onResized((e) => {
      OPTIMISTIC_FRAME.runExclusive((ref) => {
        ref.width = e.width;
        ref.height = e.height;
      });
    });

    widget.onMoved((e) => {
      OPTIMISTIC_FRAME.runExclusive((ref) => {
        ref.x = e.x;
        ref.y = e.y;
      });
    });
  }
}

export const OPTIMISTIC_FRAME = new Mutex(new OptimisiticFrame());

interface AutoSizerState {
  enabled: boolean;
  /** From which side the widget will grow */
  originX?: Alignment | null;
  /** From which side the widget will grow */
  originY?: Alignment | null;
  /** Anchor point from the most recent trigger so resizes re-anchor without clamp drift */
  anchor?: { x: number; y: number } | null;
  element: HTMLElement;
  fitOnScreen: boolean;
}

export class Widget_3 extends Widget_2 {
  protected autoSize: AutoSizerState = {
    enabled: false,
    element: document.body,
    fitOnScreen: true,
  };

  constructor() {
    super();
    this.executeAutoSize = this.executeAutoSize.bind(this);
  }

  protected setupAutoSizer(element: HTMLElement, fitOnScreen: boolean): void {
    this.autoSize = { ...this.autoSize, element, fitOnScreen, enabled: true };

    // Disable resizing by the user
    this.window.setResizable(false);

    this.onTrigger(({ desiredPosition, alignX, alignY }) => {
      OPTIMISTIC_FRAME.runExclusive(() => {
        this.autoSize.originX = alignX;
        this.autoSize.originY = alignY;
        this.autoSize.anchor = desiredPosition ? { ...desiredPosition } : null;
      });
    });

    const observer = new ResizeObserver(this.executeAutoSize);
    observer.observe(element, {
      box: "border-box",
    });
  }

  protected async executeAutoSize(): Promise<void> {
    const guard = await OPTIMISTIC_FRAME.acquire();
    const { x, y, width, height } = guard.value;
    const measuredWidth = Math.ceil(
      this.autoSize.element.scrollWidth * globalThis.window.devicePixelRatio,
    );
    const measuredHeight = Math.ceil(
      this.autoSize.element.scrollHeight * globalThis.window.devicePixelRatio,
    );

    if (measuredWidth <= 0 || measuredHeight <= 0) {
      guard.release();
      return;
    }

    let frame: { x: number; y: number; width: number; height: number };

    if (this.autoSize.anchor) {
      if (this.autoSize.fitOnScreen) {
        frame = adjustPositionByPlacement({
          frame: {
            x: this.autoSize.anchor.x,
            y: this.autoSize.anchor.y,
            width: measuredWidth,
            height: measuredHeight,
          },
          originX: this.autoSize.originX,
          originY: this.autoSize.originY,
        });
      } else {
        frame = {
          x: Math.round(
            this.autoSize.anchor.x -
              (this.autoSize.originX === Alignment.Center
                ? measuredWidth / 2
                : this.autoSize.originX === Alignment.End
                ? measuredWidth
                : 0),
          ),
          y: Math.round(
            this.autoSize.anchor.y -
              (this.autoSize.originY === Alignment.Center
                ? measuredHeight / 2
                : this.autoSize.originY === Alignment.End
                ? measuredHeight
                : 0),
          ),
          width: measuredWidth,
          height: measuredHeight,
        };
      }

      if (
        frame.x === x &&
        frame.y === y &&
        frame.width === width &&
        frame.height === height
      ) {
        guard.release();
        return;
      }
    } else {
      frame = {
        x,
        y,
        width: measuredWidth,
        height: measuredHeight,
      };

      const widthDiff = frame.width - width;
      const heightDiff = frame.height - height;

      // Only update if the difference is more than 1px (avoid infinite loops from decimal differences)
      if (widthDiff === 0 && heightDiff === 0) {
        guard.release();
        return;
      }

      if (this.autoSize.originX === Alignment.Center) {
        frame.x -= widthDiff / 2;
      } else if (this.autoSize.originX === Alignment.End) {
        frame.x -= widthDiff;
      }

      if (this.autoSize.originY === Alignment.Center) {
        frame.y -= heightDiff / 2;
      } else if (this.autoSize.originY === Alignment.End) {
        frame.y -= heightDiff;
      }

      if (this.autoSize.fitOnScreen) {
        frame = fitIntoMonitor(frame);
      }
    }

    try {
      await this.__unsafe_setSelfPosition(
        {
          left: frame.x,
          top: frame.y,
          right: frame.x + frame.width,
          bottom: frame.y + frame.height,
        },
        guard.value,
      );
    } finally {
      guard.release();
    }
  }
}
