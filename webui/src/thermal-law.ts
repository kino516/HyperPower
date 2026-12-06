/** Curve control uses curve points and ignores `tighten_power_w`. */
export function usesCurveLaw(controlLaw: string | null | undefined): boolean {
  return controlLaw === "curve";
}

export function shouldShowTightenPower(controlLaw: string | null | undefined): boolean {
  return !usesCurveLaw(controlLaw);
}
