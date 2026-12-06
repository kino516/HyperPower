/** Remove bare and valued crossorigin attributes from generated HTML tags. */
export function stripCrossoriginAttributes(html: string): string {
  return html.replace(
    /\s+crossorigin(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s/>]+))?(?=[\s/>])/gi,
    "",
  );
}
