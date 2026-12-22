import type { RequestFn } from "./helpers";
import { encodeObjectPath } from "./timeline";

/** Fractions of the upright photo: left, top, width, height. */
export type FaceBox = [number, number, number, number];

export type Person = {
  id: string;
  name: string;
  photo_count: number;
  confirmed_count: number;
  /** No confirmed photo is left, so new photos of this person are not found. */
  needs_face: boolean;
  cover: { photo: string; box: FaceBox } | null;
};

export type PeopleResponse = { active: boolean; people: Person[] };

export type PhotoFace = {
  box: FaceBox;
  score: number;
  person: { id: string; name: string; confirmed: boolean } | null;
};

export type PhotoFaces = { scanned: boolean; faces: PhotoFace[] };

export function facesApiUrl(photo: string): string {
  return `/v1/faces/objects/${encodeObjectPath(photo)}`;
}

function personApiUrl(id: string, action = ""): string {
  return `/v1/people/${encodeURIComponent(id)}${action}`;
}

/** Say who a face is. A name that is already in use adds the face to that person. */
export function nameFace(req: RequestFn, photo: string, box: FaceBox, name: string): Promise<Person> {
  return req("/v1/people", { method: "POST", body: JSON.stringify({ name, photo, box }) });
}

export function answerFace(
  req: RequestFn,
  answer: "confirm" | "reject",
  id: string,
  photo: string,
  box: FaceBox,
): Promise<Person> {
  return req(personApiUrl(id, `/${answer}`), { method: "POST", body: JSON.stringify({ photo, box }) });
}

export function renamePerson(req: RequestFn, id: string, name: string): Promise<Person> {
  return req(personApiUrl(id), { method: "PATCH", body: JSON.stringify({ name }) });
}

export function forgetPerson(req: RequestFn, id: string): Promise<null> {
  return req(personApiUrl(id), { method: "DELETE" });
}

export function photoCountLabel(count: number): string {
  return `${count} photo${count === 1 ? "" : "s"}`;
}

const percent = (value: number) => `${(value * 100).toFixed(2)}%`;

export function boxStyle([left, top, width, height]: FaceBox) {
  return { left: percent(left), top: percent(top), width: percent(width), height: percent(height) };
}

/**
 * Position of a whole photo inside a square that shows only one face with some
 * room around it. `ratio` is the photo's width divided by its height.
 */
export function faceCropStyle([left, top, width, height]: FaceBox, ratio: number) {
  // Measured in photo heights, so that both axes have the same unit.
  const side = Math.min(Math.max(width * ratio, height) * 1.5, ratio, 1);
  const start = (center: number, length: number) =>
    Math.min(Math.max(center - side / 2, 0), length - side) / side;
  return {
    width: percent(ratio / side),
    height: percent(1 / side),
    left: percent(-start((left + width / 2) * ratio, ratio)),
    top: percent(-start(top + height / 2, 1)),
  };
}
