import { createContext, useCallback, useContext, useState, type ReactNode } from "react";
import "./motion.css";

interface PauseValue {
  paused: boolean;
  setPaused(next: boolean): void;
}

const PauseContext = createContext<PauseValue>({ paused: false, setPaused: () => undefined });

export const usePause = (): PauseValue => useContext(PauseContext);

/**
 * The root of a living diagram. `data-paused` freezes every movement beneath it (comet, working
 * arc, waves) through motion.css; the Comet layer also stops starting new ones while paused.
 */
export function DvRoot({
  children,
  paused: controlled,
  className,
}: {
  children: ReactNode;
  paused?: boolean;
  className?: string;
}) {
  const [own, setOwn] = useState(false);
  const paused = controlled ?? own;
  const setPaused = useCallback((next: boolean) => setOwn(next), []);
  return (
    <PauseContext.Provider value={{ paused, setPaused }}>
      <div className={`dv-root${className ? ` ${className}` : ""}`} data-paused={paused ? "true" : "false"}>
        {children}
      </div>
    </PauseContext.Provider>
  );
}
