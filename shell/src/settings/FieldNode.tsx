import { useState, type ReactElement, type ReactNode } from "react";
import { ChevronRight, X } from "lucide-react";
import { Button, ErrorNote, Field, Select, Switch, Tip, type FieldProps } from "../ui";
import {
  defaultFor,
  enumOptions,
  fieldLabel,
  has,
  isRecord,
  nodeKind,
  pointerJoin,
  unwrapNullable,
  type SchemaNode,
} from "./schema";
import { widgetFor } from "./widgets";
import "./rows.css";

/**
 * Draws one schema node and recurses into its children.
 *
 * Controlled and save-agnostic: `value` in, `onChange` out, where `undefined` means "remove this key" (an
 * emptied optional box is never sent as `null` or `""`). Keys the schema does not declare are carried
 * through untouched, so a newer núcleo's extra field survives an edit made by an older shell.
 *
 * `errors` maps a JSON pointer to the sentence the núcleo gave for it; a node shows the one at its own
 * pointer beside its control. Nothing here validates: the núcleo is the only judge.
 */
export interface FieldNodeProps {
  node: SchemaNode;
  root: SchemaNode;
  value: unknown;
  onChange: (value: unknown) => void;
  /** This node's JSON pointer; `""` for the document. */
  path: string;
  label: string;
  errors: Record<string, string>;
  required?: boolean;
  /** The document root: its properties are drawn with no fieldset around them. */
  bare?: boolean;
  depth?: number;
  /** JSON pointers of fields not drawn. Their values stay in the body, so a save writes them back unchanged. */
  hide?: readonly string[];
  /**
   * `"stack"` (default): each field is a label over a full-width input. `"list"`: each field is one row,
   * label on the left and control on the right, in one column of titled groups; a nested object is a
   * group of its own.
   */
  layout?: FieldLayout;
  /** List layout only: how the root's fields split into groups (see `SettingsGroup`). */
  groups?: readonly SettingsGroup[];
  /** List layout only: what a nested group's heading says, when the item has a name of its own. */
  heading?: string;
  /** List layout only: the button that removes this entry, drawn in its heading. */
  action?: ReactNode;
  /** List layout only: a nested group starts open, for an entry that was just added. */
  startOpen?: boolean;
}

export type FieldLayout = "stack" | "list";

/**
 * One titled group of a list-layout document. `fields` are top-level property names, in the order drawn.
 * A property no group names joins the LAST group, so an edit never loses a field it did not know to
 * place; names the schema does not have are skipped, and a group with nothing in it is not drawn.
 * `extra` is drawn as the last row of the group (the e-mail password, which is not part of the document).
 */
export interface SettingsGroup {
  /** Absent for a group that needs no name, such as a lone on/off switch at the top. */
  title?: string;
  fields: readonly string[];
  extra?: ReactNode;
}

interface CardPlan {
  title: string | undefined;
  nodes: ReactNode[];
  extra: ReactNode;
}

function planCards(keys: readonly string[], nodes: Map<string, ReactNode>, groups: readonly SettingsGroup[]): CardPlan[] {
  const placed = new Set<string>();
  const plans: CardPlan[] = groups.map((group) => {
    const mine = group.fields.filter((key) => nodes.has(key) && !placed.has(key));
    mine.forEach((key) => placed.add(key));
    return { title: group.title, nodes: mine.map((key) => nodes.get(key)), extra: group.extra ?? null };
  });
  const rest = keys.filter((key) => !placed.has(key));
  if (rest.length > 0) {
    plans[plans.length - 1].nodes.push(...rest.map((key) => nodes.get(key)));
  }
  return plans.filter((plan) => plan.nodes.length > 0 || plan.extra !== null);
}

/** A schema that refers to itself would otherwise draw forever; past this depth a node is a JSON box. */
const MAX_FIELD_DEPTH = 8;

/** List layout: past this many characters a text is edited in a full-width box rather than the row's field. */
const LONG_TEXT = 44;

/** Whether the list layout draws this field as a titled group of its own instead of one row. */
function isGroup(schema: SchemaNode, root: SchemaNode): boolean {
  const { node } = unwrapNullable(schema, root);
  const kind = nodeKind(node);
  if (kind === "array") return nodeKind(unwrapNullable(node.items as SchemaNode, root).node) !== "string";
  return kind === "object" || kind === "map";
}

/** List layout: the on/off switch first, then the single rows, then the groups, each in schema order. */
function listOrder(keys: readonly string[], properties: Record<string, SchemaNode>, root: SchemaNode): string[] {
  const rank = (key: string): number => (key === "enabled" ? 0 : isGroup(properties[key], root) ? 2 : 1);
  return [...keys].sort((a, b) => rank(a) - rank(b));
}

function withKey(record: Record<string, unknown>, key: string, next: unknown): Record<string, unknown> {
  const copy: Record<string, unknown> = { ...record };
  if (next === undefined) delete copy[key];
  else copy[key] = next;
  return copy;
}

function RawNode(props: {
  label: string;
  helper: ReactNode;
  value: unknown;
  invalid: boolean | undefined;
  onChange: (value: unknown) => void;
}) {
  const [text, setText] = useState(() =>
    props.value === undefined ? "" : JSON.stringify(props.value, null, 2),
  );
  const [bad, setBad] = useState(false);
  return (
    <>
      <Field label={`${props.label} (JSON)`} helper={props.helper}>
        <textarea
          className="sy-field-input font-mono"
          rows={4}
          spellCheck={false}
          value={text}
          aria-invalid={bad || props.invalid === true ? true : undefined}
          onChange={(event) => {
            const next = event.target.value;
            setText(next);
            if (next.trim() === "") {
              setBad(false);
              props.onChange(undefined);
              return;
            }
            try {
              const parsed: unknown = JSON.parse(next);
              setBad(false);
              props.onChange(parsed);
            } catch {
              setBad(true);
            }
          }}
        />
      </Field>
      {bad ? <span className="sy-meta">Not valid JSON</span> : null}
    </>
  );
}

function MapAdder(props: { label: string; list: boolean; exists: (key: string) => boolean; onAdd: (key: string) => void }) {
  const [key, setKey] = useState("");
  const name = `New key for ${props.label}`;
  const box = (
    <input
      type="text"
      className="sy-field-input"
      aria-label={props.list ? name : undefined}
      placeholder={props.list ? "New entry" : undefined}
      value={key}
      onChange={(event) => { setKey(event.target.value); }}
    />
  );
  return (
    <div className={props.list ? "set-adder" : "flex items-end gap-2"}>
      {props.list ? box : <Field label={name}>{box}</Field>}
      <Button
        variant="quiet"
        aria-label={`Add entry to ${props.label}`}
        disabled={key.trim() === "" || props.exists(key.trim())}
        onClick={() => {
          props.onAdd(key.trim());
          setKey("");
        }}
      >
        Add
      </Button>
    </div>
  );
}

/** A schema description is help, so it opens on demand; `persist` keeps its text in the document. */
function aboutTip(description: string | undefined): ReactElement | undefined {
  return description === undefined ? undefined : <Tip tip={description} name="About" persist />;
}

/** Whether an error lies somewhere below this pointer. */
function hasErrorBelow(errors: Record<string, string>, path: string): boolean {
  return Object.keys(errors).some((pointer) => pointer.startsWith(`${path}/`));
}

/** What an entry calls itself, for its heading: the first of the usual naming fields that holds a text. */
function entryName(item: unknown): string | undefined {
  if (!isRecord(item)) return undefined;
  for (const key of ["label", "name", "title", "id", "model", "ref", "agent"]) {
    const text = item[key];
    if (typeof text === "string" && text.trim() !== "") return text;
  }
  return undefined;
}

/**
 * List layout, a group inside a group: one row that opens onto its fields, so a document of many entries
 * stays short. A refused field below it opens it, whatever the owner chose.
 */
function NestedGroup(props: {
  path: string;
  label: string;
  heading: string;
  tip: ReactNode;
  action: ReactNode;
  startOpen: boolean;
  hasError: boolean;
  failure: ReactNode;
  children: ReactNode;
}) {
  const [chosen, setChosen] = useState(props.startOpen);
  const open = chosen || props.hasError;
  return (
    <div data-field={props.path} role="group" aria-label={props.label} className="set-nested">
      <div className="set-nested-head">
        <button type="button" className="set-nested-toggle" aria-expanded={open} onClick={() => { setChosen(!open); }}>
          <ChevronRight aria-hidden="true" size={14} strokeWidth={2} />
          <span>{props.heading}</span>
        </button>
        {props.tip}
        {props.action}
      </div>
      {open ? <div className="set-nested-body">{props.children}</div> : null}
      {props.failure}
    </div>
  );
}

export function FieldNode(props: FieldNodeProps): ReactElement {
  const { node, root, value, onChange, path, label, errors, required = false, bare = false, depth = 0, hide } = props;
  const { layout = "stack", groups } = props;
  const list = layout === "list";
  // List layout: the entry added last, which starts open.
  const [added, setAdded] = useState<string | number | null>(null);
  // List layout: a long text gets a full-width box. Decided once, so typing never swaps the control.
  const [long] = useState(() => list && typeof value === "string" && value.length > LONG_TEXT);
  const { node: inner, nullable } = unwrapNullable(node, root);
  const optional = nullable || !required;
  const kind = depth > MAX_FIELD_DEPTH ? "raw" : nodeKind(inner);
  const message = errors[path];
  const invalid = message !== undefined ? true : undefined;
  const failure = message !== undefined ? <ErrorNote>{message}</ErrorNote> : null;

  const leaf = (control: FieldProps["children"]): ReactElement => (
    <div data-field={path} className={list ? (long ? "set-row set-row-long" : "set-row") : "flex flex-col gap-1"}>
      <Field label={label} helper={aboutTip(inner.description)}>
        {control}
      </Field>
      {failure}
    </div>
  );

  const group = (children: ReactNode): ReactElement => list && depth > 1 ? (
    <NestedGroup
      path={path}
      label={label}
      heading={props.heading ?? label}
      tip={aboutTip(inner.description)}
      action={props.action}
      startOpen={props.startOpen ?? false}
      hasError={hasErrorBelow(errors, path)}
      failure={failure}
    >
      {children}
    </NestedGroup>
  ) : list ? (
    <div data-field={path} role="group" aria-label={label} className="set-group">
      <div className="set-group-title">
        <h3>{label}</h3>
        {aboutTip(inner.description)}
      </div>
      <div className="set-list">{children}</div>
      {failure}
    </div>
  ) : (
    <div data-field={path}>
      <fieldset className="flex flex-col gap-3 rounded-lg border border-border-strong p-3">
        <legend className="px-1 text-sm">
          {label}
          {aboutTip(inner.description)}
        </legend>
        {children}
      </fieldset>
      {failure}
    </div>
  );

  const child = (
    schema: SchemaNode,
    key: string | number,
    childValue: unknown,
    childLabel: string,
    setChild: (next: unknown) => void,
    childRequired: boolean,
    entry?: Pick<FieldNodeProps, "heading" | "action" | "startOpen">,
  ): ReactElement => (
    <FieldNode
      key={String(key)}
      node={schema}
      root={root}
      value={childValue}
      onChange={setChild}
      path={pointerJoin(path, key)}
      label={childLabel}
      errors={errors}
      required={childRequired}
      depth={depth + 1}
      hide={hide}
      layout={layout}
      {...entry}
    />
  );

  /** One removable entry of a map or an array. In a list its Remove sits in its heading, or ends its row. */
  const entry = (
    schema: SchemaNode,
    key: string | number,
    entryValue: unknown,
    entryLabel: string,
    setEntry: (next: unknown) => void,
    remove: () => void,
  ): ReactElement => {
    if (list) {
      const button = (
        <button type="button" className="set-chip-remove set-entry-remove" aria-label={`Remove ${entryLabel}`} title="Remove" onClick={remove}>
          <X aria-hidden="true" size={14} strokeWidth={2} />
        </button>
      );
      if (isGroup(schema, root)) {
        const heading = typeof key === "number" ? entryName(entryValue) : undefined;
        return child(schema, key, entryValue, entryLabel, setEntry, true, { heading, action: button, startOpen: added === key });
      }
      return (
        <div key={key} className="set-entry">
          <div className="grow">{child(schema, key, entryValue, entryLabel, setEntry, true)}</div>
          {button}
        </div>
      );
    }
    return (
      <div key={key} className="flex items-end gap-2">
        <div className="grow">{child(schema, key, entryValue, entryLabel, setEntry, true)}</div>
        <Button variant="quiet" aria-label={`Remove ${entryLabel}`} onClick={remove}>
          Remove
        </Button>
      </div>
    );
  };

  switch (kind) {
    case "object": {
      const properties = inner.properties ?? {};
      const record = isRecord(value) ? value : {};
      const requiredKeys = inner.required ?? [];
      const visible = Object.keys(properties).filter((key) => !(hide?.includes(pointerJoin(path, key)) ?? false));
      const drawn = list ? listOrder(visible, properties, root) : visible;
      const fields = drawn.map((key) =>
        child(
          properties[key],
          key,
          record[key],
          fieldLabel(key),
          (next) => { onChange(withKey(record, key, next)); },
          requiredKeys.includes(key),
        ),
      );
      if (bare && list) {
        const single = drawn.filter((key) => !isGroup(properties[key], root));
        const byKey = new Map<string, ReactNode>(drawn.map((key, at) => [key, fields[at]]));
        const plans = groups === undefined
          ? [single.filter((key) => key === "enabled"), single.filter((key) => key !== "enabled")].map((keys) => ({
              title: undefined,
              nodes: keys.map((key) => byKey.get(key)),
              extra: null,
            }))
          : planCards(single, byKey, groups);
        return (
          <div className="set-groups">
            {plans.filter((plan) => plan.nodes.length > 0 || plan.extra !== null).map((plan, at) => (
              <div key={plan.title ?? at} className="set-group">
                {plan.title === undefined ? null : (
                  <div className="set-group-title"><h3>{plan.title}</h3></div>
                )}
                <div className="set-list">
                  {plan.nodes}
                  {plan.extra}
                </div>
              </div>
            ))}
            {drawn.filter((key) => !single.includes(key)).map((key) => byKey.get(key))}
          </div>
        );
      }
      if (bare) {
        return (
          <div data-field={path} className="flex flex-col gap-3">
            {fields}
          </div>
        );
      }
      return group(fields);
    }

    case "map": {
      const record = isRecord(value) ? value : {};
      const valueSchema = inner.additionalProperties as SchemaNode;
      return group(
        <>
          {Object.keys(record).map((key) =>
            entry(
              valueSchema,
              key,
              record[key],
              key,
              (next) => { onChange(withKey(record, key, next)); },
              () => { onChange(withKey(record, key, undefined)); },
            ),
          )}
          <MapAdder
            label={label}
            list={list}
            exists={(key) => has(record, key)}
            onAdd={(key) => { setAdded(key); onChange(withKey(record, key, defaultFor(valueSchema, root))); }}
          />
        </>,
      );
    }

    case "array": {
      const items = Array.isArray(value) ? (value as unknown[]) : [];
      const itemSchema = inner.items as SchemaNode;
      if (list && nodeKind(unwrapNullable(itemSchema, root).node) === "string") {
        // Compact: small wrapping inputs with an × each, and one Add, in a single row named by the field.
        const texts = items.map((item) => (typeof item === "string" ? item : ""));
        const itemFailures = texts.map((_, index) => errors[pointerJoin(path, index)]);
        return (
          <div data-field={path} className="set-row set-array">
            <div className="set-array-head">
              <span className="set-array-label">{label}</span>
              {aboutTip(inner.description)}
              <Button
                variant="quiet"
                aria-label={`Add ${label}`}
                onClick={() => { onChange([...items, defaultFor(itemSchema, root)]); }}
              >
                Add
              </Button>
            </div>
            {texts.length > 0 ? (
              <ul className="set-chips" aria-label={label}>
                {texts.map((text, index) => (
                  <li key={index} className="set-chip">
                    <input
                      type="text"
                      className="sy-field-input set-chip-input"
                      aria-label={`${label} ${index + 1}`}
                      aria-invalid={itemFailures[index] !== undefined ? true : undefined}
                      size={Math.max(4, text.length + 1)}
                      value={text}
                      onChange={(event) => {
                        onChange(items.map((old, at) => (at === index ? event.target.value : old)));
                      }}
                    />
                    <button
                      type="button"
                      className="set-chip-remove"
                      aria-label={`Remove ${text === "" ? `${label} ${index + 1}` : text}`}
                      onClick={() => { onChange(items.filter((_, at) => at !== index)); }}
                    >
                      <X aria-hidden="true" size={12} strokeWidth={2} />
                    </button>
                  </li>
                ))}
              </ul>
            ) : null}
            {itemFailures.map((text, index) =>
              text === undefined ? null : <ErrorNote key={index}>{text}</ErrorNote>,
            )}
            {failure}
          </div>
        );
      }
      return group(
        <>
          {items.map((item, index) =>
            entry(
              itemSchema,
              index,
              item,
              `${label} ${index + 1}`,
              (next) => { onChange(items.map((old, at) => (at === index ? next : old))); },
              () => { onChange(items.filter((_, at) => at !== index)); },
            ),
          )}
          <div className={list ? "set-adder" : undefined}>
            <Button
              variant="quiet"
              aria-label={`Add ${label}`}
              onClick={() => { setAdded(items.length); onChange([...items, defaultFor(itemSchema, root)]); }}
            >
              Add
            </Button>
          </div>
        </>,
      );
    }

    case "string": {
      const text = typeof value === "string" ? value : "";
      const emit = (next: string) => { onChange(next === "" && optional ? undefined : next); };
      const widget = widgetFor(inner);
      if (widget === null && long) {
        return leaf(
          <textarea rows={4} value={text} aria-invalid={invalid} onChange={(event) => { emit(event.target.value); }} />,
        );
      }
      if (widget !== null) {
        const Control = widget.Control;
        return leaf(<Control value={text} onChange={emit} nullable={optional} aria-invalid={invalid} />);
      }
      return leaf(
        <input
          type="text"
          className="sy-field-input"
          value={text}
          aria-invalid={invalid}
          onChange={(event) => { emit(event.target.value); }}
        />,
      );
    }

    case "integer":
    case "number": {
      return leaf(
        <input
          type="number"
          className="sy-field-input"
          min={inner.minimum}
          max={inner.maximum}
          value={typeof value === "number" ? String(value) : ""}
          aria-invalid={invalid}
          onChange={(event) => {
            const text = event.target.value.trim();
            if (text === "") {
              onChange(undefined);
              return;
            }
            const parsed = Number(text);
            if (Number.isNaN(parsed)) return;
            onChange(kind === "integer" ? Math.trunc(parsed) : parsed);
          }}
        />,
      );
    }

    case "boolean": {
      const checked = value === undefined || value === null ? inner.default === true : value === true;
      if (list) {
        return (
          <div data-field={path} className="set-row set-row-switch">
            <div>
              <span className="set-row-name">
                <span>{label}</span>
                {aboutTip(inner.description)}
              </span>
              <Switch label={label} labelHidden checked={checked} onChange={(next) => { onChange(next); }} />
            </div>
            {failure}
          </div>
        );
      }
      return (
        <div data-field={path} className={list ? "set-row set-row-switch" : "flex flex-col gap-1"}>
          <div className="flex items-center gap-2">
            <Switch
              label={label}
              checked={checked}
              onChange={(next) => { onChange(next); }}
            />
            {aboutTip(inner.description)}
          </div>
          {failure}
        </div>
      );
    }

    case "enum": {
      const options = enumOptions(inner) ?? [];
      const text = typeof value === "string" ? value : "";
      return leaf(
        <Select
          value={text}
          aria-invalid={invalid}
          onChange={(event) => {
            const next = event.target.value;
            onChange(next === "" && optional ? undefined : next);
          }}
        >
          {optional || text === "" ? <option value=""></option> : null}
          {text !== "" && !options.includes(text) ? <option value={text}>{text}</option> : null}
          {options.map((option) => (
            <option key={option} value={option}>
              {option}
            </option>
          ))}
        </Select>,
      );
    }

    case "raw":
      return (
        <div data-field={path} className={list ? "set-row set-row-long" : "flex flex-col gap-1"}>
          <RawNode label={label} helper={aboutTip(inner.description)} value={value} invalid={invalid} onChange={onChange} />
          {failure}
        </div>
      );
  }
}
