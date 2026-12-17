import { createContext, useContext, useEffect, useState, type ReactNode } from "react";

// The title a detail page registers for the phone top bar; the parent's label is the fallback.
interface PageTitleValue {
  title: string | undefined;
  setTitle: (title: string | undefined) => void;
}

const PageTitleContext = createContext<PageTitleValue>({ title: undefined, setTitle: () => undefined });

export function PageTitleProvider({ children }: { children: ReactNode }) {
  const [title, setTitle] = useState<string | undefined>(undefined);
  return <PageTitleContext.Provider value={{ title, setTitle }}>{children}</PageTitleContext.Provider>;
}

/** What the top bar should show right now, if a page registered one. */
export function useRegisteredTitle(): string | undefined {
  return useContext(PageTitleContext).title;
}

/** A detail page names itself for the top bar. Cleared when the page unmounts. */
export function usePageTitle(title: string | undefined): void {
  const { setTitle } = useContext(PageTitleContext);
  useEffect(() => {
    setTitle(title);
    return () => setTitle(undefined);
  }, [title, setTitle]);
}
