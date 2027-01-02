export const mac = /Mac|iPhone|iPad/.test(navigator.platform);
export const copyShortcut = mac ? '⌘+C' : 'Ctrl+C';

export async function copyText(text: string) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    // Some file:// browsers only support a user-initiated copy event.
    // Supply plain text without moving focus or changing the editor selection.
    let written = false;
    function write(event: ClipboardEvent) {
      if (!event.clipboardData) return;
      event.preventDefault();
      event.clipboardData.setData('text/plain', text);
      written = true;
    }
    document.addEventListener('copy', write);
    try {
      return document.execCommand('copy') && written;
    } catch {
      return false;
    } finally {
      document.removeEventListener('copy', write);
    }
  }
}
