import { clsx, type ClassValue } from "clsx";
import { twMerge } from "tailwind-merge";

/**
 * Join class names, and let the last conflicting one win.
 *
 * Every component copied out of a registry expects this function under this name.
 *
 * `clsx` flattens the conditionals; `twMerge` is the half that matters: without it
 * `cn("px-2", "px-4")` yields both classes and the winner is whichever sits later in the generated
 * stylesheet. With it, the later argument wins.
 */
export function cn(...inputs: ClassValue[]): string {
  return twMerge(clsx(inputs));
}
