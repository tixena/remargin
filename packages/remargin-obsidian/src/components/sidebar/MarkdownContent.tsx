/** Renders comment markdown through Obsidian's own renderer. */

import { MarkdownRenderer } from "obsidian";
import { useEffect, useRef } from "react";
import { findRadixScrollViewport } from "@/components/sidebar/scrollViewport";
import { usePlugin } from "@/hooks/usePlugin";
import { cn } from "@/lib/utils";
import { whenVisible } from "@/lib/whenVisible";

/** Props for {@link MarkdownContent}. */
interface MarkdownContentProps {
  content: string;
  sourcePath: string;
  className?: string;
}

/**
 * Renders `content` as Markdown. In the sidebar the render waits until the element is scrolled
 * near, because each one is slow and the Inbox mounts one per comment; until then the element
 * holds the plain text. Editor widgets render at once.
 */
export function MarkdownContent({ content, sourcePath, className }: MarkdownContentProps) {
  const ref = useRef<HTMLDivElement>(null);
  const plugin = usePlugin();

  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const render = () => {
      el.empty();
      void MarkdownRenderer.render(plugin.app, content, el, sourcePath, plugin);
    };
    const viewport = findRadixScrollViewport(el);
    if (!viewport) {
      render();
      return () => el.empty();
    }
    el.textContent = content;
    const cancel = whenVisible(el, viewport, render);
    return () => {
      cancel();
      el.empty();
    };
  }, [content, sourcePath, plugin]);

  return <div ref={ref} className={cn("remargin-markdown-content", className)} />;
}
