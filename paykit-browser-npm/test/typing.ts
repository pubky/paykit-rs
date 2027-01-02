/** Whether two types are the same. */
export type Same<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;

/** Compiles only with the right answer to whether two types are the same. */
export function same<A, B>(answer: Same<A, B>): boolean {
  return answer;
}

/** The parts of the union `Declared`, and of the entries of a list in it, that no sample has. */
type UnseenParts<Declared, Sample> = Declared extends unknown
  ? [Extract<Sample, Declared>] extends [never]
    ? { unseen: Declared }
    : Declared extends readonly (infer Entry)[]
      ? UnseenParts<Entry, Extract<Sample, Declared>[number & keyof Extract<Sample, Declared>]>
      : never
  : never;

/**
 * What the type `Declared` allows, itself or in one of its members, that no sample has: `never` if
 * there is nothing. The samples have every member, so one that may be left out is `undefined` here.
 */
export type Unseen<Declared, Sample> = Declared extends unknown
  ? [Extract<Sample, Declared>] extends [never]
    ? { unseen: Declared }
    : Declared extends object
      ? {
          [Member in keyof Declared]-?: UnseenParts<
            Declared[Member],
            Extract<Sample, Declared>[Member]
          >;
        }[keyof Declared]
      : never
  : never;
