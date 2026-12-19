import * as React from "react";
import { createPortal } from "react-dom";

import { cn } from "@/lib/utils";

interface PopoverContextValue {
  open: boolean;
  setOpen: (open: boolean) => void;
  contentId: string;
  openedByKeyboardRef: React.RefObject<boolean>;
  // React 19: useRef<T>(null) yields RefObject<T | null>.
  triggerRef: React.RefObject<HTMLButtonElement | null>;
  contentRef: React.RefObject<HTMLDivElement | null>;
}

const PopoverContext = React.createContext<PopoverContextValue | null>(null);

function usePopoverContext() {
  const context = React.useContext(PopoverContext);
  if (!context) {
    throw new Error("Popover components must be used within a Popover");
  }
  return context;
}

const FOCUSABLE_SELECTOR = [
  "button:not([disabled])",
  "[href]",
  "input:not([disabled])",
  "select:not([disabled])",
  "textarea:not([disabled])",
  '[tabindex]:not([tabindex="-1"])',
].join(", ");

interface PopoverProps {
  children: React.ReactNode;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
}

const Popover = ({ children, open: controlledOpen, onOpenChange }: PopoverProps) => {
  const [internalOpen, setInternalOpen] = React.useState(false);
  const contentId = React.useId();
  const openedByKeyboardRef = React.useRef(false);
  const triggerRef = React.useRef<HTMLButtonElement>(null);
  const contentRef = React.useRef<HTMLDivElement>(null);

  const open = controlledOpen !== undefined ? controlledOpen : internalOpen;
  const setOpen = React.useCallback(
    (value: boolean) => {
      if (controlledOpen === undefined) {
        setInternalOpen(value);
      }
      onOpenChange?.(value);
    },
    [controlledOpen, onOpenChange]
  );

  // Close on click outside and Escape (restoring focus to trigger on Escape)
  React.useEffect(() => {
    if (!open) return;

    const handleClickOutside = (e: MouseEvent) => {
      const target = e.target as Node;
      // Don't close if clicking on trigger or inside content
      if (triggerRef.current?.contains(target)) return;
      if (contentRef.current?.contains(target)) return;
      setOpen(false);
    };

    const handleEscape = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        setOpen(false);
        triggerRef.current?.focus();
      }
    };

    // Use 'click' instead of 'mousedown' to allow onClick handlers to fire first
    document.addEventListener("click", handleClickOutside);
    document.addEventListener("keydown", handleEscape);

    return () => {
      document.removeEventListener("click", handleClickOutside);
      document.removeEventListener("keydown", handleEscape);
    };
  }, [open, setOpen]);

  return (
    <PopoverContext.Provider
      value={{ open, setOpen, contentId, openedByKeyboardRef, triggerRef, contentRef }}
    >
      {children}
    </PopoverContext.Provider>
  );
};

interface PopoverTriggerProps {
  children: React.ReactElement;
  asChild?: boolean;
}

const PopoverTrigger = React.forwardRef<HTMLButtonElement, PopoverTriggerProps>(
  ({ children, asChild }, ref) => {
    const { open, setOpen, contentId, openedByKeyboardRef, triggerRef } = usePopoverContext();
    const setTriggerNode = React.useCallback(
      (node: HTMLButtonElement | null) => {
        triggerRef.current = node;
        if (typeof ref === "function") {
          ref(node);
        } else if (ref) {
          ref.current = node;
        }
      },
      [ref, triggerRef]
    );

    if (asChild && React.isValidElement(children)) {
      const childProps = children.props as {
        onClick?: (event: React.MouseEvent) => void;
        onKeyDown?: (event: React.KeyboardEvent) => void;
        onPointerDown?: (event: React.PointerEvent) => void;
        "aria-haspopup"?: React.AriaAttributes["aria-haspopup"];
        ref?: React.Ref<HTMLButtonElement>;
      };
      return React.cloneElement(children as React.ReactElement<Record<string, unknown>>, {
        ref: setTriggerNode,
        "aria-expanded": open,
        "aria-haspopup": childProps["aria-haspopup"] ?? "dialog",
        "aria-controls": open ? contentId : undefined,
        onPointerDown: (e: React.PointerEvent) => {
          openedByKeyboardRef.current = false;
          childProps.onPointerDown?.(e);
        },
        onKeyDown: (e: React.KeyboardEvent) => {
          if (e.key === "Enter" || e.key === " ") {
            openedByKeyboardRef.current = true;
          }
          childProps.onKeyDown?.(e);
        },
        onClick: (e: React.MouseEvent) => {
          if (e.detail === 0) {
            openedByKeyboardRef.current = true;
          }
          childProps.onClick?.(e);
          setOpen(!open);
        },
      });
    }

    return (
      <button
        ref={setTriggerNode}
        type="button"
        aria-expanded={open}
        aria-haspopup="dialog"
        aria-controls={open ? contentId : undefined}
        onPointerDown={() => {
          openedByKeyboardRef.current = false;
        }}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            openedByKeyboardRef.current = true;
          }
        }}
        onClick={(e) => {
          if (e.detail === 0) {
            openedByKeyboardRef.current = true;
          }
          setOpen(!open);
        }}
      >
        {children}
      </button>
    );
  }
);
PopoverTrigger.displayName = "PopoverTrigger";

interface PopoverContentProps extends React.HTMLAttributes<HTMLDivElement> {
  align?: "start" | "center" | "end";
  side?: "top" | "bottom" | "left" | "right";
  sideOffset?: number;
}

const PopoverContent = React.forwardRef<HTMLDivElement, PopoverContentProps>(
  ({ className, align = "center", side = "bottom", sideOffset = 8, children, tabIndex, ...props }, ref) => {
    const { open, contentId, openedByKeyboardRef, triggerRef, contentRef } = usePopoverContext();
    const [position, setPosition] = React.useState({ top: 0, left: 0 });

    React.useEffect(() => {
      if (!open || !triggerRef.current) return;

      const trigger = triggerRef.current.getBoundingClientRect();
      const content = contentRef.current;

      let top = 0;
      let left = 0;

      if (side === "bottom") {
        top = trigger.bottom + sideOffset;
      } else if (side === "top") {
        top = trigger.top - sideOffset - (content?.offsetHeight || 0);
      }

      if (align === "start") {
        left = trigger.left;
      } else if (align === "center") {
        left = trigger.left + trigger.width / 2 - (content?.offsetWidth || 0) / 2;
      } else if (align === "end") {
        left = trigger.right - (content?.offsetWidth || 0);
      }

      // Clamp to viewport
      left = Math.max(8, Math.min(left, window.innerWidth - (content?.offsetWidth || 0) - 8));
      top = Math.max(8, Math.min(top, window.innerHeight - (content?.offsetHeight || 0) - 8));

      setPosition({ top, left });
    }, [open, align, side, sideOffset, triggerRef, contentRef]);

    // Move focus into portaled content when opened by keyboard
    React.useEffect(() => {
      if (!open || !openedByKeyboardRef.current) return;
      openedByKeyboardRef.current = false;

      const frame = requestAnimationFrame(() => {
        const container = contentRef.current;
        if (!container) return;
        const firstFocusable = container.querySelector<HTMLElement>(FOCUSABLE_SELECTOR);
        if (firstFocusable) {
          firstFocusable.focus();
        } else {
          container.focus();
        }
      });

      return () => cancelAnimationFrame(frame);
    }, [open, openedByKeyboardRef, contentRef]);

    if (!open) return null;

    return createPortal(
      <div
        id={contentId}
        tabIndex={tabIndex ?? -1}
        ref={(node) => {
          (contentRef as React.MutableRefObject<HTMLDivElement | null>).current = node;
          if (typeof ref === "function") ref(node);
          else if (ref) ref.current = node;
        }}
        className={cn(
          "ui-popover-slot-1",
          "ui-popover-slot-2",
          className
        )}
        style={{
          position: "fixed",
          top: position.top,
          left: position.left,
        }}
        {...props}
      >
        {children}
      </div>,
      document.body
    );
  }
);
PopoverContent.displayName = "PopoverContent";

export { Popover, PopoverTrigger, PopoverContent };
