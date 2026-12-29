"""Stand in for docker, gh and sleep in test-publish.py."""

# Every registry operation starts this file, so keep the imports small.
import hashlib
import json
import os
import sys

REVISION = "org.opencontainers.image.revision"


def fake_tool(argv):
    tool, args = os.path.basename(argv[0]), argv[1:]
    if tool == "sleep":
        return
    path = os.environ["REGISTRY"]
    with open(path) as file:
        state = json.load(file)
    out = ""

    def digest(ref):
        name, _, pinned = ref.partition("@")
        found = pinned or state["tags"].get(name)
        if found not in state["blobs"]:
            sys.exit(f"ERROR: {ref}: not found")
        return found

    def store(ref, blob):
        key = "sha256:" + hashlib.sha256(json.dumps(blob).encode()).hexdigest()
        state["blobs"][key] = blob
        state["tags"][ref] = key

    state["calls"].append([tool, *args])
    if tool == "gh":
        endpoint = args[1]
        if "/releases?" in endpoint:
            out = "\n".join(state.get("releases", []))
        elif endpoint.endswith("/git/ref/heads/main"):
            out = state["history"][-1]
        else:
            if state.pop("fail_comparison_once", False):
                with open(path, "w") as file:
                    json.dump(state, file)
                print('{"message":"Service Unavailable"}')
                sys.exit(1)
            base, _, commit = endpoint.rpartition("/")[2].partition("...")
            order = [state["history"].index(sha) for sha in (base, commit)]
            out = "identical" if order[0] == order[1] else "ahead" if order[0] < order[1] else "behind"
    elif state["outage"] and args[0] in ("push", "pull", "buildx"):
        sys.exit("ERROR: failed to do request: 503 Service Unavailable")
    elif args[0] == "load":
        image, arch = os.path.basename(args[2]).removesuffix(".tar.gz").rsplit("-", 1)
        with open(args[2]) as file:
            state["local"][f"sync-ci/{image}:{arch}"] = json.load(file)
    elif args[:2] == ["image", "inspect"]:
        blob = state["local"][args[4]]
        out = "linux/" + blob["arch"] if "Architecture" in args[3] else blob["revision"]
    elif args[0] == "tag":
        state["local"][args[2]] = state["local"][args[1]]
    elif args[0] == "push":
        store(args[1], state["local"][args[1]])
    elif args[0] == "pull":
        digest(args[3])
    elif args[:3] == ["buildx", "imagetools", "create"]:
        rest, tags, sources = args[3:], [], []
        while rest:
            word = rest.pop(0)
            tags.append(rest.pop(0)) if word == "--tag" else sources.append(word)
        found = [digest(ref) for ref in sources]
        blob = state["blobs"][found[0]] if len(found) == 1 else {"manifests": found}
        for tag in tags:
            store(tag, blob)
    elif args[:3] == ["buildx", "imagetools", "inspect"]:
        ref = args[4] if args[3] == "--raw" else args[3]
        key = digest(ref)
        children = [state["blobs"][child] for child in state["blobs"][key]["manifests"]]
        if args[3] == "--raw":
            out = json.dumps({"manifests": [
                {"platform": {"os": "linux", "architecture": child["arch"]}} for child in children
            ]})
        elif "--format" in args:
            out = json.dumps({"linux/" + child["arch"]: {
                "config": {"Labels": {REVISION: child["revision"]}},
            } for child in children})
        else:
            out = f"Name:      {ref}\nMediaType: index\nDigest:    {key}"
    else:
        sys.exit(f"Unexpected command {argv}")
    with open(path, "w") as file:
        json.dump(state, file)
    if out:
        print(out)


fake_tool(sys.argv[1:])
