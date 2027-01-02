/** Whether two types are the same. */
export type Same<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;

/** Compiles only with the right answer to whether two types are the same. */
export function same<A, B>(answer: Same<A, B>): boolean {
  return answer;
}

/** What the samples have as `Member`: `undefined` for one that leaves it out. */
type Given<Sample, Member extends PropertyKey> = Sample extends unknown
  ? Member extends keyof Sample
    ? Sample[Member]
    : undefined
  : never;

/** The names among the texts of samples, whose type is any text. */
type Names<Sample, OpenText> = Sample extends string
  ? Sample extends OpenText
    ? never
    : { name: Sample }
  : never;

/** As `Unseen`, of a member or an entry: of a list its entries, and nothing of an object's members. */
type UnseenParts<Declared, Sample, OpenText> = Declared extends unknown
  ? [Extract<Sample, Declared>] extends [never]
    ? { unseen: Declared }
    : string extends Declared
      ? Names<Sample, OpenText>
      : Declared extends readonly (infer Entry)[]
        ? UnseenParts<
            Entry,
            Extract<Sample, Declared>[number & keyof Extract<Sample, Declared>],
            OpenText
          >
        : never
  : never;

/**
 * What the type `Declared` allows, itself or in one of its members, that no sample has: `never` if
 * there is nothing. A member that may be left out is `undefined` in the samples that do.
 *
 * Where the type is `string`, it is also each text of a sample that isn't one of `OpenText`: a name of a
 * closed set, which the type should list.
 */
export type Unseen<Declared, Sample, OpenText = string> = Declared extends unknown
  ? [Extract<Sample, Declared>] extends [never]
    ? { unseen: Declared }
    : string extends Declared
      ? Names<Sample, OpenText>
      : Declared extends object
        ? {
            [Member in keyof Declared]-?: UnseenParts<
              Declared[Member],
              Given<Extract<Sample, Declared>, Member>,
              OpenText
            >;
          }[keyof Declared]
        : never
  : never;

/** What the samples of each list leave unseen of the list's type. `never` for every list is right. */
export type UnseenInLists<
  Types,
  Lists extends Record<keyof Types, readonly unknown[]>,
  OpenText = string,
> = { [List in keyof Types]: Unseen<Types[List], Lists[List][number], OpenText> };
