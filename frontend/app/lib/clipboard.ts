/**
 * Copy text on both secure and plain-HTTP dashboards. `navigator.clipboard`
 * only exists in a secure context, so a dashboard served over HTTP (an IP or
 * a bare host on port 8000) needs the textarea fallback or the button does
 * nothing at all.
 *
 * Inside a modal dialog pass an element of the dialog as `container`: its focus
 * trap takes focus back from a textarea outside it and the copy fails.
 */
export async function copyText(
  text: string,
  container: HTMLElement = document.body
): Promise<boolean> {
  if (window.isSecureContext && navigator.clipboard) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Permission denied or blocked: fall through to the legacy path.
    }
  }

  const area = document.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.style.position = "fixed";
  area.style.top = "-1000px";
  area.style.opacity = "0";
  container.appendChild(area);
  area.select();
  area.setSelectionRange(0, text.length);

  let ok = false;
  try {
    ok = document.execCommand("copy");
  } catch {
    ok = false;
  }
  container.removeChild(area);
  return ok;
}
