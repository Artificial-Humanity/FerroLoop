import { useRef, useState } from "react";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { HubApiClient, HubApiError } from "../api/client";
import {
  NewProjectModal,
  deriveProjectSlug,
} from "../components/settings/NewProjectModal";
import type { CreateProjectRequest, ProjectSummary } from "../types/api";

const CREATED: ProjectSummary = {
  id: "alpha",
  slug: "alpha",
  name: "Alpha",
  kind: "project",
  path: "/work/alpha",
  has_git: false,
  purpose: null,
  tracker: null,
  store_path: null,
  active_agent_count: 0,
};

function setup(
  createProject: (req: CreateProjectRequest) => Promise<ProjectSummary> = async () =>
    CREATED,
  existingSlugs: string[] = ["taken"],
) {
  const create = vi.fn(createProject);
  const onClose = vi.fn();
  const onCreated = vi.fn();
  const view = render(
    <NewProjectModal
      isOpen
      apiClient={{ createProject: create }}
      existingSlugs={existingSlugs}
      onClose={onClose}
      onCreated={onCreated}
    />,
  );
  return { create, onClose, onCreated, ...view };
}

function type(testId: string, value: string) {
  fireEvent.change(screen.getByTestId(testId), { target: { value } });
}

async function submit() {
  await act(async () => {
    fireEvent.click(screen.getByTestId("new-project-submit"));
  });
}

function fillProject() {
  type("new-project-name", "Alpha");
  type("new-project-path", "/work/alpha");
}

const FORMAT_CONSENT_LABEL =
  "Every FerroLoop process that opens this store runs a compatible version";
const FORMAT_CONSENT_MESSAGE = "Store format upgrade required.";

function formatConsentRefusal() {
  return Response.json(
    { error: FORMAT_CONSENT_MESSAGE, needs_raise_format: true },
    { status: 409 },
  );
}

function formatConsentError(status: number, marker: boolean | string) {
  return new HubApiError(status, FORMAT_CONSENT_MESSAGE, undefined, undefined, {
    needs_raise_format: marker,
  });
}

function fillNestedProject(kind: ProjectSummary["kind"] = "project") {
  type("new-project-name", "Lab / Alpha");
  if (kind === "virtual") {
    fireEvent.click(screen.getByTestId("new-project-kind-virtual"));
  } else {
    type("new-project-path", "/work/alpha");
  }
  fireEvent.click(screen.getByRole("checkbox", { name: "Create missing parent groups" }));
}

describe("deriveProjectSlug", () => {
  it("retains flat underscores and uses dashes within hierarchy segments", () => {
    expect(deriveProjectSlug("My_Project")).toBe("my_project");
    expect(deriveProjectSlug("  My Cool_Project!! ")).toBe("my-cool_project");
    expect(deriveProjectSlug("Lab/My_Project")).toBe("lab-my-project");
    expect(deriveProjectSlug("--A  b--")).toBe("a-b");
    expect(deriveProjectSlug("***")).toBe("");
  });

  it("normalizes accents and leaves non-Latin names empty", () => {
    expect(deriveProjectSlug("Café")).toBe("cafe");
    expect(deriveProjectSlug("Über Projekt")).toBe("uber-projekt");
    expect(deriveProjectSlug("日本語")).toBe("");
  });
});

describe("NewProjectModal", () => {
  it.each(["project", "virtual"] as const)(
    "leaves the Hub to resolve the historical slug when both the old and suggested %s slugs are taken",
    async (kind) => {
      const name = "Kaggle/Pokémon";
      const path = "/work/pokemon";
      const legacySlug = "kaggle-pok-mon";
      const legacyProject = {
        ...CREATED,
        id: legacySlug,
        slug: legacySlug,
        name,
        kind,
        path: kind === "project" ? path : null,
      };
      const fetchImpl = vi.fn(async (_input: RequestInfo | URL, _init?: RequestInit) =>
        Response.json(legacyProject),
      );
      const client = new HubApiClient({ baseUrl: "http://hub.test", fetchImpl });
      const { onCreated } = setup((request) => client.createProject(request), [legacySlug, "kaggle-pokemon"]);
      type("new-project-name", name);
      if (kind === "virtual") {
        fireEvent.click(screen.getByTestId("new-project-kind-virtual"));
      } else {
        type("new-project-path", path);
      }
      fireEvent.click(screen.getByRole("checkbox", { name: "Create missing parent groups" }));
      expect(screen.getByTestId("new-project-slug")).toHaveValue("kaggle-pokemon");
      await submit();

      expect(fetchImpl).toHaveBeenCalledTimes(1);
      const [url, init] = fetchImpl.mock.calls[0];
      expect(url).toBe("http://hub.test/api/v1/projects");
      expect(init?.method).toBe("POST");
      expect(JSON.parse(String(init?.body))).toEqual(
        kind === "project"
          ? { name, kind, path, create_parent: true, create_only: true }
          : { name, kind, create_parent: true, create_only: true },
      );
      expect(onCreated).toHaveBeenCalledWith(legacyProject);
    },
  );

  it("previews a hierarchical slug and only sends parent creation when checked", async () => {
    const { create } = setup();
    type("new-project-name", "Café / R&D / Mobile");
    type("new-project-path", "/work/mobile");
    expect(screen.getByTestId("new-project-slug")).toHaveValue("cafe-r-d-mobile");
    const createParent = screen.getByRole("checkbox", { name: "Create missing parent groups" });
    expect(createParent).not.toBeChecked();
    fireEvent.click(createParent);
    await submit();
    expect(create).toHaveBeenCalledWith({
      name: "Café / R&D / Mobile",
      kind: "project",
      create_only: true,
      path: "/work/mobile",
      create_parent: true,
    });
  });

  it.each(["project", "virtual"] as const)(
    "waits for explicit format consent and a second submit for a first linked %s",
    async (kind) => {
      const created = { ...CREATED, kind, path: kind === "project" ? "/work/alpha" : null };
      const fetchImpl = vi
        .fn(async (_input: RequestInfo | URL, _init?: RequestInit) =>
          Response.json(created, { status: 201 }),
        )
        .mockImplementationOnce(async () => formatConsentRefusal());
      const client = new HubApiClient({ baseUrl: "http://hub.test", fetchImpl });
      const { onClose, onCreated } = setup((req) => client.createProject(req));
      fillNestedProject(kind);
      expect(screen.queryByRole("checkbox", { name: FORMAT_CONSENT_LABEL })).toBeNull();
      await submit();

      const consent = screen.getByRole("checkbox", { name: FORMAT_CONSENT_LABEL });
      expect(consent).not.toBeChecked();
      expect(consent).toHaveAccessibleDescription(/store format/i);
      expect(consent).toHaveFocus();
      expect(screen.getByTestId("new-project-name")).toHaveValue("Lab / Alpha");
      const createButton = screen.getByTestId("new-project-submit");
      expect(createButton).toBeDisabled();
      await act(async () => fireEvent.submit(createButton.closest("form")!));
      expect(fetchImpl).toHaveBeenCalledTimes(1);
      expect(onCreated).not.toHaveBeenCalled();
      expect(onClose).not.toHaveBeenCalled();

      fireEvent.click(consent);
      expect(createButton).not.toBeDisabled();
      expect(fetchImpl).toHaveBeenCalledTimes(1);
      await submit();

      expect(fetchImpl).toHaveBeenCalledTimes(2);
      const [initial, confirmed] = fetchImpl.mock.calls.map(([, init]) =>
        JSON.parse(String(init?.body)),
      );
      expect(initial).toEqual({
        name: "Lab / Alpha",
        kind,
        create_parent: true,
        create_only: true,
        ...(kind === "project" ? { path: "/work/alpha" } : {}),
      });
      expect(confirmed).toEqual({ ...initial, raise_format: true });
      expect(onCreated).toHaveBeenCalledExactlyOnceWith(created);
      expect(onClose).toHaveBeenCalledTimes(1);
    },
  );

  it.each(["project", "virtual"] as const)(
    "can cancel required format consent for the first linked %s",
    async (kind) => {
      const { create, onClose, onCreated } = setup(() =>
        Promise.reject(formatConsentError(409, true)),
      );
      fillNestedProject(kind);
      await submit();
      expect(screen.getByRole("checkbox", { name: FORMAT_CONSENT_LABEL })).not.toBeChecked();

      fireEvent.click(screen.getByTestId("new-project-cancel"));

      expect(create).toHaveBeenCalledTimes(1);
      expect(onClose).toHaveBeenCalledTimes(1);
      expect(onCreated).not.toHaveBeenCalled();
    },
  );

  it("drops pending or confirmed format consent when the project details change", async () => {
    const { create } = setup(() => Promise.reject(formatConsentError(409, true)));
    fillNestedProject();
    await submit();
    expect(screen.getByRole("checkbox", { name: FORMAT_CONSENT_LABEL })).not.toBeChecked();

    type("new-project-name", "Lab / Beta");
    expect(screen.queryByRole("checkbox", { name: FORMAT_CONSENT_LABEL })).toBeNull();
    await submit();
    fireEvent.click(screen.getByRole("checkbox", { name: FORMAT_CONSENT_LABEL }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Create missing parent groups" }));
    expect(screen.queryByRole("checkbox", { name: FORMAT_CONSENT_LABEL })).toBeNull();
    await submit();

    expect(create).toHaveBeenCalledTimes(3);
    expect(create.mock.calls.map(([req]) => req)).toEqual([
      { kind: "project", name: "Lab / Alpha", path: "/work/alpha", create_only: true, create_parent: true },
      { kind: "project", name: "Lab / Beta", path: "/work/alpha", create_only: true, create_parent: true },
      { kind: "project", name: "Lab / Beta", path: "/work/alpha", create_only: true },
    ]);
    expect(screen.getByRole("checkbox", { name: FORMAT_CONSENT_LABEL })).not.toBeChecked();
  });

  it.each([
    new Error(FORMAT_CONSENT_MESSAGE),
    formatConsentError(409, "true"),
    formatConsentError(403, true),
  ])("keeps ordinary failures in the existing error flow", async (error) => {
    const { create } = setup(() => Promise.reject(error));
    fillNestedProject();
    await submit();

    expect(create).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("alert")).toHaveTextContent(error.message);
    expect(screen.queryByRole("checkbox", { name: FORMAT_CONSENT_LABEL })).toBeNull();
    expect(screen.getByTestId("new-project-submit")).toHaveFocus();
  });

  it("requires an explicit slug if part of a name uses untranslatable letters", async () => {
    const { create } = setup();
    type("new-project-name", "Lab / 東京");
    type("new-project-path", "/work/tokyo");
    expect(screen.getByTestId("new-project-slug")).toHaveValue("");
    await submit();
    expect(screen.getByText(/Enter a slug/)).toBeInTheDocument();
    expect(create).not.toHaveBeenCalled();
    type("new-project-slug", "lab_tokyo");
    await submit();
    expect(create).toHaveBeenCalledWith({
      name: "Lab / 東京",
      slug: "lab_tokyo",
      kind: "project",
      create_only: true,
      path: "/work/tokyo",
    });
  });

  it("rejects empty hierarchy segments before asking the hub to create them", async () => {
    const { create } = setup();
    type("new-project-name", "Lab // Mobile");
    type("new-project-slug", "mobile");
    type("new-project-path", "/work/mobile");
    await submit();
    expect(screen.getByText(/non-empty segments/)).toBeInTheDocument();
    expect(create).not.toHaveBeenCalled();
  });

  it("renders nothing when closed", () => {
    render(
      <NewProjectModal
        isOpen={false}
        apiClient={{ createProject: vi.fn() }}
        existingSlugs={[]}
        onClose={vi.fn()}
        onCreated={vi.fn()}
      />,
    );
    expect(screen.queryByTestId("new-project-modal")).toBeNull();
  });

  it("is an accessible dialog with initial focus on Name", () => {
    setup();
    const dialog = screen.getByRole("dialog");
    expect(dialog).toHaveAttribute("aria-modal", "true");
    expect(dialog).toHaveAccessibleName("New Project / Virtual Group");
    expect(screen.getByTestId("new-project-name")).toHaveFocus();
  });

  it("defaults to Directory Project with its full field set", () => {
    setup();
    expect(screen.getByTestId("new-project-kind-project")).toBeChecked();
    expect(screen.getByTestId("new-project-kind-virtual")).not.toBeChecked();
    for (const id of [
      "name",
      "slug",
      "path",
      "purpose",
      "git-init",
      "github",
    ]) {
      expect(screen.getByTestId(`new-project-${id}`)).toBeInTheDocument();
    }
    expect(screen.getByTestId("new-project-git-init")).not.toBeChecked();
    expect(screen.getByText(/Git is not required/)).toBeInTheDocument();
    // Credential only appears once a tracker is entered.
    expect(screen.queryByTestId("new-project-credential")).toBeNull();
    type("new-project-github", "acme/repo");
    expect(screen.getByTestId("new-project-credential")).toHaveValue("app");
  });

  it("renders only name, slug and purpose for a Virtual Group", () => {
    setup();
    fireEvent.click(screen.getByTestId("new-project-kind-virtual"));
    for (const id of ["name", "slug", "purpose"]) {
      expect(screen.getByTestId(`new-project-${id}`)).toBeInTheDocument();
    }
    for (const id of ["path", "git-init", "github", "credential"]) {
      expect(screen.queryByTestId(`new-project-${id}`)).toBeNull();
    }
  });

  it("derives the slug from the name until the slug is edited", () => {
    setup();
    type("new-project-name", "Research Lab 2");
    expect(screen.getByTestId("new-project-slug")).toHaveValue("research-lab-2");
    type("new-project-slug", "my-slug");
    type("new-project-name", "Something Else");
    expect(screen.getByTestId("new-project-slug")).toHaveValue("my-slug");
  });

  it("sends the exact body for a full Directory Project", async () => {
    const { create, onCreated, onClose } = setup();
    type("new-project-name", "  Alpha Project ");
    type("new-project-path", " /work/alpha ");
    type("new-project-purpose", "  Does alpha things ");
    fireEvent.click(screen.getByTestId("new-project-git-init"));
    type("new-project-github", " acme/alpha.repo ");
    fireEvent.change(screen.getByTestId("new-project-credential"), {
      target: { value: "env" },
    });
    await submit();
    expect(create).toHaveBeenCalledTimes(1);
    expect(create.mock.calls[0][0]).toStrictEqual({
      name: "Alpha Project",
      kind: "project",
      create_only: true,
      purpose: "Does alpha things",
      path: "/work/alpha",
      git_init: true,
      github: "acme/alpha.repo",
      credential: "env",
    });
    expect(onCreated).toHaveBeenCalledWith(CREATED);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("sends a create-only request for a minimal Directory Project", async () => {
    const { create } = setup();
    fillProject();
    await submit();
    expect(create.mock.calls[0][0]).toStrictEqual({
      name: "Alpha",
      kind: "project",
      create_only: true,
      path: "/work/alpha",
    });
  });

  it("rejects a home-relative path because the hub does not expand it", async () => {
    const { create } = setup();
    type("new-project-name", "Alpha");
    type("new-project-path", "~/work/alpha");
    await submit();
    expect(create).not.toHaveBeenCalled();
    expect(screen.getByTestId("new-project-path")).toHaveAccessibleDescription(
      "Directory path must be absolute (start with /).",
    );
  });

  it("omits git_init and credential when git init is off and no tracker is set", async () => {
    const { create } = setup();
    fillProject();
    fireEvent.click(screen.getByTestId("new-project-git-init"));
    fireEvent.click(screen.getByTestId("new-project-git-init"));
    await submit();
    const body = create.mock.calls[0][0];
    expect(body).not.toHaveProperty("git_init");
    expect(body).not.toHaveProperty("credential");
    expect(body).not.toHaveProperty("github");
  });

  it("lets the slug be emptied and retyped without refilling it", () => {
    setup();
    type("new-project-name", "My App");
    type("new-project-slug", "custom");
    type("new-project-slug", "");
    expect(screen.getByTestId("new-project-slug")).toHaveValue("");
    type("new-project-slug", "b");
    expect(screen.getByTestId("new-project-slug")).toHaveValue("b");
    type("new-project-name", "Other");
    expect(screen.getByTestId("new-project-slug")).toHaveValue("b");
  });

  it("uses the hub default after an emptied slug is refilled on blur", async () => {
    const { create } = setup();
    type("new-project-path", "/work/alpha");
    type("new-project-name", "My App");
    type("new-project-slug", "custom");
    type("new-project-slug", "");
    fireEvent.blur(screen.getByTestId("new-project-slug"));
    expect(screen.getByTestId("new-project-slug")).toHaveValue("my-app");
    // Derivation is live again.
    type("new-project-name", "Third One");
    expect(screen.getByTestId("new-project-slug")).toHaveValue("third-one");
    await submit();
    expect(create.mock.calls[0][0]).not.toHaveProperty("slug");
  });

  it("sends the edited slug even when it matches the original preview", async () => {
    const { create } = setup();
    fillProject();
    type("new-project-slug", "custom");
    type("new-project-slug", "alpha");
    await submit();
    expect(create.mock.calls[0][0]).toHaveProperty("slug", "alpha");
  });

  it("does not touch a non-empty slug on blur", () => {
    setup();
    type("new-project-name", "My App");
    type("new-project-slug", "custom");
    fireEvent.blur(screen.getByTestId("new-project-slug"));
    expect(screen.getByTestId("new-project-slug")).toHaveValue("custom");
  });

  it("re-derives an emptied slug when the name is edited", () => {
    setup();
    type("new-project-name", "First");
    type("new-project-slug", "custom");
    type("new-project-name", "Second");
    expect(screen.getByTestId("new-project-slug")).toHaveValue("custom");
    type("new-project-slug", "");
    type("new-project-name", "Third One");
    expect(screen.getByTestId("new-project-slug")).toHaveValue("third-one");
  });

  it("sends a Virtual Group without the Directory Project fields, even if typed before", async () => {
    const { create } = setup();
    fillProject();
    fireEvent.click(screen.getByTestId("new-project-git-init"));
    type("new-project-github", "acme/alpha");
    fireEvent.change(screen.getByTestId("new-project-credential"), {
      target: { value: "env" },
    });
    type("new-project-purpose", "Council scope");
    fireEvent.click(screen.getByTestId("new-project-kind-virtual"));
    // Name, slug and purpose survive the switch.
    expect(screen.getByTestId("new-project-name")).toHaveValue("Alpha");
    expect(screen.getByTestId("new-project-slug")).toHaveValue("alpha");
    expect(screen.getByTestId("new-project-purpose")).toHaveValue("Council scope");
    await submit();
    expect(create.mock.calls[0][0]).toStrictEqual({
      name: "Alpha",
      kind: "virtual",
      create_only: true,
      purpose: "Council scope",
    });
  });

  it("discards hidden field values when switching back to Directory Project", () => {
    setup();
    type("new-project-path", "/work/alpha");
    fireEvent.click(screen.getByTestId("new-project-kind-virtual"));
    fireEvent.click(screen.getByTestId("new-project-kind-project"));
    expect(screen.getByTestId("new-project-path")).toHaveValue("");
    expect(screen.getByTestId("new-project-git-init")).not.toBeChecked();
  });

  describe("validation blocks the request", () => {
    it("requires a name", async () => {
      const { create } = setup();
      type("new-project-path", "/work/x");
      await submit();
      expect(create).not.toHaveBeenCalled();
      const name = screen.getByTestId("new-project-name");
      expect(name).toHaveAttribute("aria-invalid", "true");
      expect(name).toHaveAccessibleDescription("Name is required.");
      expect(name).toHaveFocus();
    });

    it("requires a slug", async () => {
      const { create } = setup();
      // A non-Latin name derives an empty slug.
      type("new-project-name", "日本語");
      type("new-project-path", "/work/alpha");
      await submit();
      expect(create).not.toHaveBeenCalled();
      expect(screen.getByTestId("new-project-slug")).toHaveAccessibleDescription(
        /starts with a lowercase letter.*64.*underscores/,
      );
    });

    it("rejects a malformed slug", async () => {
      const { create } = setup();
      fillProject();
      type("new-project-slug", "-Bad_Slug");
      await submit();
      expect(create).not.toHaveBeenCalled();
      expect(screen.getByTestId("new-project-slug")).toHaveAttribute(
        "aria-invalid",
        "true",
      );
    });

    it.each(["2alpha", "a".repeat(65)])("rejects a slug outside the hub's grammar (%s)", async (slug) => {
      const { create } = setup();
      fillProject();
      type("new-project-slug", slug);
      await submit();
      expect(create).not.toHaveBeenCalled();
      expect(screen.getByTestId("new-project-slug")).toHaveAttribute("aria-invalid", "true");
    });

    it("rejects an explicitly chosen duplicate slug client-side", async () => {
      const { create } = setup();
      type("new-project-name", "A different name");
      type("new-project-slug", "taken");
      type("new-project-path", "/work/taken");
      await submit();
      expect(create).not.toHaveBeenCalled();
      expect(screen.getByTestId("new-project-slug")).toHaveAccessibleDescription(
        /already exists/,
      );
    });

    it("requires a path for a Directory Project", async () => {
      const { create } = setup();
      type("new-project-name", "Alpha");
      await submit();
      expect(create).not.toHaveBeenCalled();
      expect(screen.getByTestId("new-project-path")).toHaveAccessibleDescription(
        "Directory path is required.",
      );
    });

    it("asks for an absolute path", async () => {
      const { create } = setup();
      type("new-project-name", "Alpha");
      type("new-project-path", "relative/dir");
      await submit();
      expect(create).not.toHaveBeenCalled();
      expect(screen.getByTestId("new-project-path")).toHaveAccessibleDescription(
        /absolute/,
      );
    });

    it("rejects a malformed GitHub tracker but allows it empty", async () => {
      const { create } = setup();
      fillProject();
      type("new-project-github", "not a repo");
      await submit();
      expect(create).not.toHaveBeenCalled();
      expect(screen.getByTestId("new-project-github")).toHaveAttribute(
        "aria-invalid",
        "true",
      );
      type("new-project-github", "");
      await submit();
      expect(create).toHaveBeenCalledTimes(1);
    });

    it.each([
      ["Artificial-Humanity/FerroLoop", true],
      ["o/r.x", true],
      ["o/r.git", false],
      ["../..", false],
      ["./.", false],
      ["-/-", false],
      ["https://github.com/o/r", false],
      ["o r/x", false],
    ])("GitHub tracker %s is valid: %s", async (value, valid) => {
      const { create } = setup();
      fillProject();
      type("new-project-github", value);
      await submit();
      expect(create).toHaveBeenCalledTimes(valid ? 1 : 0);
      if (!valid) {
        expect(screen.getByTestId("new-project-github")).toHaveAttribute(
          "aria-invalid",
          "true",
        );
      }
    });

    it("does not require a path for a Virtual Group", async () => {
      const { create } = setup();
      fireEvent.click(screen.getByTestId("new-project-kind-virtual"));
      type("new-project-name", "Council");
      await submit();
      expect(create).toHaveBeenCalledTimes(1);
    });
  });

  it("shows the server error and keeps the values", async () => {
    const { create, onClose, onCreated } = setup(async () => {
      throw new Error("slug alpha already exists (409)");
    });
    fillProject();
    type("new-project-purpose", "Keep me");
    await submit();
    expect(create).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("alert")).toHaveTextContent(
      "slug alpha already exists (409)",
    );
    expect(screen.getByTestId("new-project-error")).toBeInTheDocument();
    expect(screen.getByTestId("new-project-name")).toHaveValue("Alpha");
    expect(screen.getByTestId("new-project-path")).toHaveValue("/work/alpha");
    expect(screen.getByTestId("new-project-purpose")).toHaveValue("Keep me");
    expect(screen.getByTestId("new-project-submit")).not.toBeDisabled();
    expect(onClose).not.toHaveBeenCalled();
    expect(onCreated).not.toHaveBeenCalled();
  });

  it("moves focus to the submit button after a failed create", async () => {
    setup(async () => {
      throw new Error("nope");
    });
    fillProject();
    screen.getByTestId("new-project-path").focus();
    await submit();
    expect(screen.getByRole("alert")).toHaveTextContent("nope");
    expect(screen.getByTestId("new-project-submit")).toHaveFocus();
  });

  it("shows a generic message for a non-Error rejection", async () => {
    const { onClose } = setup(() => Promise.reject("boom"));
    fillProject();
    await submit();
    expect(screen.getByRole("alert")).toHaveTextContent(
      "Could not create the project.",
    );
    expect(onClose).not.toHaveBeenCalled();
  });

  it("sends exactly one request when the form is submitted twice", async () => {
    let resolve!: (p: ProjectSummary) => void;
    const { create } = setup(
      () => new Promise<ProjectSummary>((r) => (resolve = r)),
    );
    fillProject();
    const form = screen.getByTestId("new-project-submit").closest("form")!;
    await act(async () => {
      fireEvent.submit(form);
      fireEvent.submit(form);
    });
    expect(create).toHaveBeenCalledTimes(1);
    await act(async () => resolve(CREATED));
  });

  it("disables the form and buttons while busy and ignores close gestures", async () => {
    let resolve!: (p: ProjectSummary) => void;
    const { onClose } = setup(
      () => new Promise<ProjectSummary>((r) => (resolve = r)),
    );
    fillProject();
    await submit();
    for (const id of [
      "kind-project",
      "kind-virtual",
      "name",
      "slug",
      "path",
      "purpose",
      "git-init",
      "github",
      "submit",
      "cancel",
    ]) {
      expect(screen.getByTestId(`new-project-${id}`)).toBeDisabled();
    }
    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.click(screen.getByTestId("new-project-modal-backdrop"));
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => resolve(CREATED));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("closes on Escape, backdrop click and Cancel but not on dialog clicks", () => {
    const { onClose } = setup();
    fireEvent.click(screen.getByTestId("new-project-modal"));
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByTestId("new-project-modal-backdrop"));
    expect(onClose).toHaveBeenCalledTimes(2);
    fireEvent.click(screen.getByTestId("new-project-cancel"));
    expect(onClose).toHaveBeenCalledTimes(3);
  });

  it("traps Tab inside the dialog", () => {
    setup();
    const dialog = screen.getByTestId("new-project-modal");
    const submitBtn = screen.getByTestId("new-project-submit");
    const first = screen.getByTestId("new-project-kind-project");
    submitBtn.focus();
    fireEvent.keyDown(dialog, { key: "Tab" });
    expect(first).toHaveFocus();
    fireEvent.keyDown(dialog, { key: "Tab", shiftKey: true });
    expect(submitBtn).toHaveFocus();
  });

  it("wraps Tab around the checked radio when Virtual Group is selected", () => {
    setup();
    fireEvent.click(screen.getByTestId("new-project-kind-virtual"));
    const dialog = screen.getByTestId("new-project-modal");
    const virtual = screen.getByTestId("new-project-kind-virtual");
    const submitBtn = screen.getByTestId("new-project-submit");
    virtual.focus();
    fireEvent.keyDown(dialog, { key: "Tab", shiftKey: true });
    expect(submitBtn).toHaveFocus();
    fireEvent.keyDown(dialog, { key: "Tab" });
    expect(virtual).toHaveFocus();
  });

  describe("returning focus to the opener", () => {
    // The opener is deliberately not focused before the click, as Safari and
    // Firefox on macOS do not focus a button on click.
    function Host({
      createProject = vi.fn(async () => CREATED),
    }: {
      createProject?: (req: CreateProjectRequest) => Promise<ProjectSummary>;
    }) {
      const [open, setOpen] = useState(false);
      const openerRef = useRef<HTMLElement | null>(null);
      return (
        <>
          <button
            data-testid="opener"
            onClick={(e) => {
              openerRef.current = e.currentTarget;
              setOpen(true);
            }}
          >
            open
          </button>
          <NewProjectModal
            isOpen={open}
            apiClient={{ createProject }}
            existingSlugs={[]}
            returnFocusTo={openerRef}
            onClose={() => setOpen(false)}
            onCreated={vi.fn()}
          />
        </>
      );
    }

    function openIt() {
      render(<Host />);
      const opener = screen.getByTestId("opener");
      expect(opener).not.toHaveFocus();
      fireEvent.click(opener);
      expect(screen.getByTestId("new-project-name")).toHaveFocus();
      return opener;
    }

    it("on Escape", () => {
      const opener = openIt();
      fireEvent.keyDown(window, { key: "Escape" });
      expect(screen.queryByTestId("new-project-modal")).toBeNull();
      expect(opener).toHaveFocus();
    });

    it("on Cancel", () => {
      const opener = openIt();
      fireEvent.click(screen.getByTestId("new-project-cancel"));
      expect(screen.queryByTestId("new-project-modal")).toBeNull();
      expect(opener).toHaveFocus();
    });

    it("on backdrop click", () => {
      const opener = openIt();
      fireEvent.click(screen.getByTestId("new-project-modal-backdrop"));
      expect(screen.queryByTestId("new-project-modal")).toBeNull();
      expect(opener).toHaveFocus();
    });

    it("on a successful create", async () => {
      const opener = openIt();
      fillProject();
      await submit();
      expect(screen.queryByTestId("new-project-modal")).toBeNull();
      expect(opener).toHaveFocus();
    });
  });
});
