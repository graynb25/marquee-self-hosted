const WEB_CLIENT_PATH = /^(.*)\/web(?:\/(?:index\.html)?)?$/;

export function tidyServerAddress(value: string): string {
  const typed = value.trim();
  if (typed.startsWith("/")) return typed;
  const scheme = isPrivateHostInput(typed) ? "http" : "https";
  const address = typed.includes("://") ? typed : `${scheme}://${typed}`;
  if (!URL.canParse(address)) return typed;

  const url = new URL(address);
  const isHttp = url.protocol === "http:" || url.protocol === "https:";
  const webClient = WEB_CLIENT_PATH.exec(url.pathname);
  const isWebClientRoute = url.hash === "" || url.hash.startsWith("#/");
  const hasExtras = url.search !== "" || url.username !== "" || url.password !== "";
  if (!isHttp || !webClient || !isWebClientRoute || hasExtras) return address;
  return `${url.origin}${webClient[1]}`;
}

export function isPrivateHostInput(value: string): boolean {
  const typed = value.trim();
  const address = typed.includes("://") ? typed : `http://${typed}`;
  if (!URL.canParse(address)) return false;
  const host = new URL(address).hostname.toLowerCase().replace(/\.$/, "");
  if (!host) return false;
  if (host.startsWith("[")) return !isGlobalUnicastIpv6(host.slice(1));
  if (host === "localhost" || host.endsWith(".localhost")) return true;
  const ipv4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(host);
  if (ipv4) {
    const octets = ipv4.slice(1).map(Number);
    if (octets.some((part) => !Number.isFinite(part) || part > 255)) return false;
    const [first, second] = octets;
    if (first === undefined || second === undefined) return false;
    return (
      first === 10 ||
      first === 127 ||
      (first === 169 && second === 254) ||
      (first === 172 && second >= 16 && second <= 31) ||
      (first === 192 && second === 168) ||
      (first === 100 && second >= 64 && second <= 127)
    );
  }
  if (!host.includes(".")) return true;
  return [
    ".local",
    ".lan",
    ".internal",
    ".localdomain",
    ".home.arpa",
    ".home",
    ".intranet",
    ".plex.direct",
  ].some((suffix) => host.endsWith(suffix));
}

function isGlobalUnicastIpv6(host: string): boolean {
  const firstSegment = parseInt(host, 16);
  return firstSegment >= 0x2000 && firstSegment <= 0x3fff;
}
