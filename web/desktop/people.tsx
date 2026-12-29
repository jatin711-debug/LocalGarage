import { useEffect, useId, useState } from "react";
import type { CSSProperties, FormEvent, ReactNode } from "react";
import { AlertDialog, Button, Empty, Input } from "./components";
import { thumbnailApiUrl } from "../src/shared/helpers";
import type { RequestFn } from "../src/shared/helpers";
import {
  answerFace, boxStyle, faceCropStyle, facesApiUrl, forgetPerson, nameFace, photoCountLabel, renamePerson,
} from "../src/shared/people";
import type { FaceBox, Person, PhotoFace, PhotoFaces } from "../src/shared/people";

const message = (cause: unknown) => (cause instanceof Error ? cause.message : "Something went wrong");

function FaceImage({ src, box }: { src: string; box: FaceBox }) {
  const [style, setStyle] = useState<CSSProperties>({ visibility: "hidden" });
  return (
    <img
      src={src}
      style={style}
      alt=""
      decoding="async"
      draggable={false}
      onLoad={({ currentTarget: img }) => setStyle(faceCropStyle(box, img.naturalWidth / img.naturalHeight))}
    />
  );
}

export function PersonAvatar({ person }: { person: Person }) {
  const { cover, name } = person;
  return (
    <span className="face-avatar" aria-hidden="true">
      {cover
        ? <FaceImage key={`${cover.photo}:${cover.box}`} src={thumbnailApiUrl(cover.photo)} box={cover.box} />
        : name.slice(0, 1).toUpperCase()}
    </span>
  );
}

export function PeopleScreen({ people, onOpen }: { people: Person[]; onOpen: (person: Person) => void }) {
  if (!people.length)
    return (
      <Empty icon="people" title="Name someone to start" text="Open a photo, choose a face beside it and type a name. Other photos of that person are then found for you." />
    );
  return (
    <div className="people-grid">
      {people.map((person) => (
        <button type="button" className="person-card" key={person.id} onClick={() => onOpen(person)}>
          <PersonAvatar person={person} />
          <strong title={person.name}>{person.name}</strong>
          <small>{person.needs_face ? "Needs a new face" : photoCountLabel(person.photo_count)}</small>
        </button>
      ))}
    </div>
  );
}

/** Heading of the library while it shows one person's photos. */
export function PersonBar({
  person, request, onChanged, onClose,
}: {
  person: Person;
  request: RequestFn;
  onChanged: () => void;
  onClose: () => void;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  const [forgetting, setForgetting] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  async function run(action: () => Promise<unknown>, done: () => void) {
    setBusy(true);
    setError("");
    try {
      await action();
      done();
      onChanged();
    } catch (cause) {
      setError(message(cause));
    } finally {
      setBusy(false);
      setForgetting(false);
    }
  }

  function rename(event: FormEvent) {
    event.preventDefault();
    const name = draft?.trim();
    if (name) void run(() => renamePerson(request, person.id, name), () => setDraft(null));
  }

  return (
    <section className="person-bar" aria-label={`Photos of ${person.name}`}>
      <PersonAvatar person={person} />
      {draft === null ? (
        <>
          <div className="person-bar-name">
            <h1 title={person.name}>{person.name}</h1>
          </div>
          <Button size="sm" variant="outline" onClick={() => setDraft(person.name)}>Rename</Button>
          <Button size="sm" variant="ghost" onClick={() => setForgetting(true)}>Forget</Button>
          <Button size="sm" variant="ghost" onClick={onClose}>All people</Button>
        </>
      ) : (
        <form className="face-form" onSubmit={rename}>
          <Input value={draft} maxLength={100} autoFocus aria-label="New name" onChange={(event) => setDraft(event.target.value)} />
          <Button size="sm" type="submit" disabled={busy || !draft.trim()}>Save</Button>
          <Button size="sm" type="button" variant="ghost" onClick={() => { setDraft(null); setError(""); }}>Cancel</Button>
        </form>
      )}
      {person.needs_face && <p className="quiet">None of the photos you confirmed are left. Confirm a face in another photo so new ones are found.</p>}
      {error && <p className="form-error" role="alert">{error}</p>}
      <AlertDialog
        open={forgetting}
        title={`Forget ${person.name}?`}
        description="The name and your corrections are deleted. The photos stay in your library."
        confirmLabel="Forget"
        busy={busy}
        onConfirm={() => void run(() => forgetPerson(request, person.id), onClose)}
        onCancel={() => setForgetting(false)}
      />
    </section>
  );
}

/** A photo with its faces marked, and a panel beside it to say who they are. */
export function PhotoWithFaces({
  photo, src, people, request, onChanged, controls, details,
}: {
  photo: string;
  src: string;
  people: Person[];
  request: RequestFn;
  onChanged: () => void;
  controls: ReactNode;
  details: ReactNode;
}) {
  const [found, setFound] = useState<PhotoFaces | null>(null);
  const [active, setActive] = useState<number | null>(null);
  const [name, setName] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const namesId = useId();

  useEffect(() => {
    const controller = new AbortController();
    request(facesApiUrl(photo), { signal: controller.signal }).then(setFound, () => {});
    return () => controller.abort();
  }, [photo]);

  const faces = found?.faces ?? [];
  const face: PhotoFace | undefined = active === null ? undefined : faces[active];
  const label = (item: PhotoFace) => item.person?.name ?? "Add name";

  function choose(index: number) {
    setActive((current) => (current === index ? null : index));
    setName("");
    setError("");
  }

  async function save(action: () => Promise<unknown>) {
    setBusy(true);
    setError("");
    try {
      await action();
      setFound(await request(facesApiUrl(photo)));
      setActive(null);
      setName("");
      onChanged();
    } catch (cause) {
      setError(message(cause));
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      <div className="stage">
      <div className="photo-stage">
        <img src={src} decoding="async" alt={photo} />
        {faces.map((item, index) => (
          <button
            type="button"
            key={index}
            className={`face-box ${active === index ? "active" : ""}`}
            style={boxStyle(item.box)}
            title={label(item)}
            aria-label={`Face ${index + 1}: ${label(item)}`}
            onClick={() => choose(index)}
          />
        ))}
      </div>
      {controls}
      </div>
      <aside className="viewer-side">
      {details}
      {found && !found.scanned && <p className="quiet">This photo has not been checked for faces yet.</p>}
      {faces.length > 0 && (
        <section>
          <h3>People in this photo</h3>
          <div className="face-strip" role="group" aria-label="Faces in this photo">
            {faces.map((item, index) => (
              <button
                type="button"
                key={index}
                className={`face-chip ${active === index ? "active" : ""}`}
                aria-pressed={active === index}
                onClick={() => choose(index)}
              >
                <span className="face-avatar" aria-hidden="true"><FaceImage src={src} box={item.box} /></span>
                <span className={item.person ? "" : "unnamed"}>{label(item)}</span>
              </button>
            ))}
          </div>
          {face && (
            <form
              className="face-form"
              onSubmit={(event) => {
                event.preventDefault();
                if (name.trim()) void save(() => nameFace(request, photo, face.box, name.trim()));
              }}
            >
              {face.person && (
                <>
                  {!face.person.confirmed && (
                    <Button size="sm" type="button" disabled={busy} onClick={() => void save(() => answerFace(request, "confirm", face.person!.id, photo, face.box))}>
                      Yes, {face.person.name}
                    </Button>
                  )}
                  <Button size="sm" type="button" variant="outline" disabled={busy} onClick={() => void save(() => answerFace(request, "reject", face.person!.id, photo, face.box))}>
                    Not {face.person.name}
                  </Button>
                </>
              )}
              <Input
                key={active}
                value={name}
                list={namesId}
                maxLength={100}
                autoFocus={!face.person}
                placeholder={face.person ? "Someone else…" : "Who is this?"}
                aria-label="Name of this person"
                onChange={(event) => setName(event.target.value)}
              />
              <datalist id={namesId}>{people.map((person) => <option key={person.id} value={person.name} />)}</datalist>
              <Button size="sm" type="submit" disabled={busy || !name.trim()}>{busy ? "Saving…" : "Save"}</Button>
            </form>
          )}
          {error && <p className="form-error" role="alert">{error}</p>}
        </section>
      )}
      </aside>
    </>
  );
}
