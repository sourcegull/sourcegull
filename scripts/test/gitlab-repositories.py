"""Run with scripts/dev gitlab repositories against the seeded development GitLab.

A temporary Sourcegull instance receives real system hooks on the Compose network.
Its database, subgroup, hook and projects belong only to this run.
"""

import json
import os
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from contextlib import ExitStack
from http.cookiejar import CookieJar

GITLAB = os.environ.get("SOURCEGULL_TEST_GITLAB_URL", "http://gitlab.localhost:8929")
TOKEN = "glpat-sourcegull-dev-root"
APP = f"http://{socket.gethostbyname(socket.gethostname())}:7080"
POSTGRES = "postgres://sourcegull:sourcegull@postgres:5432/"
COOKIES = CookieJar()
SESSION = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(COOKIES))


def request(method, url, headers, body=None, client=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data, {"Content-Type": "application/json", **headers}, method=method)
    try:
        with (client.open if client else urllib.request.urlopen)(req, timeout=30) as resp:
            return json.loads(resp.read() or b"null")
    except urllib.error.HTTPError as e:
        raise RuntimeError(f"{method} {url}: {e.code} {e.read()[:300]}") from e


def gitlab(method, path, body=None):
    return request(method, GITLAB + "/api/v4/" + path, {"PRIVATE-TOKEN": TOKEN}, body)


def delete(resource, field):
    # GitLab changes the path when it schedules deletion. Permanent removal requires
    # the new path, even if the request uses the numeric ID.
    gitlab("DELETE", resource)
    for _ in range(30):
        try:
            item = gitlab("GET", resource)
        except RuntimeError as e:
            if isinstance(e.__cause__, urllib.error.HTTPError) and e.__cause__.code == 404:
                return
            raise
        if item.get("marked_for_deletion_on"):
            params = urllib.parse.urlencode({"permanently_remove": "true", "full_path": item[field]})
            gitlab("DELETE", resource + "?" + params)
            return
        time.sleep(1)
    raise RuntimeError(f"{resource} was not marked for deletion")


def wait(label, condition):
    for _ in range(90):
        if condition():
            print(f"PASS  {label}", flush=True)
            return
        time.sleep(1)
    raise RuntimeError(f"Timed out waiting for {label}")


def ready():
    try:
        with urllib.request.urlopen(APP + "/healthz", timeout=2) as response:
            return response.status == 200
    except OSError:
        return False


def admin():
    headers = {"X-Requested-With": "Sourcegull"}
    request("POST", APP + "/-/sign-up", headers, {
        "username": "admin", "email": "admin@example.com", "password": uuid.uuid4().hex,
    }, SESSION)

    def graphql(query, **variables):
        result = request("POST", APP + "/.api/graphql", headers,
                         {"query": query, "variables": variables}, SESSION)
        if result.get("errors"):
            raise RuntimeError(result["errors"])
        return result["data"]

    user = graphql("{ currentUser { id } }")["currentUser"]
    token = graphql('''mutation($u: ID!) {
        createAccessToken(user: $u, scopes: ["user:all"], note: "repository test") { token }
    }''', u=user["id"])["createAccessToken"]["token"]
    COOKIES.clear()
    headers["Authorization"] = "token " + token
    return graphql


def exercise(db, stack):
    graphql = admin()
    path = "repo-sync-" + uuid.uuid4().hex[:10]
    group = gitlab("POST", "groups", {"name": path, "path": path, "parent_id": gitlab("GET", "groups/acme")["id"]})
    gid = group["id"]
    stack.callback(delete, f"groups/{gid}", "full_path")
    prefix = group["full_path"] + "/"
    sub = gitlab("POST", "groups", {"parent_id": gid, "name": "sub", "path": "sub"})

    def project(name):
        return gitlab("POST", "projects", {"namespace_id": gid, "name": name, "initialize_with_readme": True})

    anchor = project("anchor")
    secret = uuid.uuid4().hex
    config = {"url": GITLAB, "token": TOKEN,
              "systemHook": True, "webhooks": [{"secret": secret}]}
    service = graphql("""mutation($input: AddExternalServiceInput!) {
        addExternalService(input: $input) { id webhookURL }
    }""", input={"kind": "GITLAB", "displayName": path, "config": json.dumps(config)})["addExternalService"]
    conn = service["id"]

    def repos(indexed=False):
        result = graphql("""query($id: ID!, $include: Boolean!) {
            repositories(externalService: $id, indexed: true, notIndexed: $include) { nodes { id name } }
        }""", id=conn, include=not indexed)["repositories"]
        return {r["name"].split("/", 1)[1]: r["id"] for r in result["nodes"]}

    def job():
        result = graphql("""query($id: ID!) { node(id: $id) { ... on ExternalService {
            syncJobs(first: 1) { nodes { state reason fullSync reposDeleted failureMessage } }
        } } }""", id=conn)
        return result["node"]["syncJobs"]["nodes"][0]

    def edit(operation, projects, changed=True):
        query = f"""mutation($input: ExternalServiceRepositoriesInput!) {{
            edit: {operation}(input: $input) {{ changed warnings }}
        }}"""
        result = graphql(query, input={"externalService": conn, "repositories": projects})["edit"]
        assert result["changed"] == changed, result

    def select(operation, input_type, **fields):
        query = f"""mutation($input: {input_type}!) {{
            edit: {operation}(input: $input) {{ changed warnings }}
        }}"""
        for changed in (True, False):
            result = graphql(query, input={"externalService": conn, **fields})["edit"]
            assert result["changed"] == changed, result

    select("addGroupsToExternalService", "ExternalServiceGroupsInput", groups=[group["full_path"]])
    wait("nested group indexed by path", lambda: prefix + "anchor" in repos(True))
    select("removeGroupsFromExternalService", "RemoveExternalServiceGroupsInput", groups=[group["full_path"]])
    wait("remove last group", lambda: not repos())
    select("addGroupsToExternalService", "ExternalServiceGroupsInput", groups=[str(gid)])
    wait("group indexed by ID", lambda: prefix + "anchor" in repos(True))
    select("addExclusionsToExternalService", "ExternalServiceExclusionsInput", repositories=[str(anchor["id"])])
    wait("exclude group project", lambda: not repos())
    select("removeExclusionsFromExternalService", "ExternalServiceExclusionsInput", repositories=[str(anchor["id"])])
    wait("restore group project", lambda: prefix + "anchor" in repos(True))
    with ExitStack() as hooks:
        hook = gitlab("POST", "hooks", {"url": service["webhookURL"], "token": secret, "push_events": False})
        hooks.callback(gitlab, "DELETE", f"hooks/{hook['id']}")
        resource = f"projects/{project('created')['id']}"
        wait("create", lambda: prefix + "created" in repos() and job()["reason"] == "webhook" and job()["fullSync"])
        rid = repos()[prefix + "created"]
        gitlab("PUT", resource, {"name": "renamed", "path": "renamed"})
        wait("rename preserves identity", lambda: repos().get(prefix + "renamed") == rid)
        gitlab("PUT", resource + "/transfer", {"namespace": sub["id"]})
        wait("transfer preserves identity", lambda: repos().get(prefix + "sub/renamed") == rid)
        gitlab("PUT", f"groups/{sub['id']}", {"path": "moved"})
        wait("group rename preserves project identity", lambda: repos().get(prefix + "moved/renamed") == rid)
        delete(resource, "path_with_namespace")
        wait("destroy", lambda: set(repos()) == {prefix + "anchor"} and job()["reposDeleted"] == 1)

    add = "addRepositoriesToExternalService"
    remove = "removeRepositoriesFromExternalService"
    paths = ["acme/api", "community/docs"]
    ids = [str(anchor["id"])]
    edit(add, paths)
    edit(add, paths, False)
    wait("bulk add and index", lambda: set(repos(True)) == {*paths, prefix + "anchor"})
    edit(remove, paths + ids)
    edit(remove, paths + ids, False)
    wait("remove explicit and discovered projects", lambda: not repos())
    edit(add, ids)
    wait("re-add by ID", lambda: prefix + "anchor" in repos(True))
    edit(add, [prefix + "missing"])
    wait("missing explicit project", lambda: job()["failureMessage"] and prefix + "anchor" in repos())
    edit(remove, [prefix + "missing"])
    wait("recover after removing stale selection", lambda: job()["state"] == "COMPLETED" and job()["fullSync"])

    # No system hook. Age the successful listing to exercise hourly reconciliation.
    missed = project("missed")
    subprocess.run(["psql", db, "-v", "ON_ERROR_STOP=1", "-c",
                    "UPDATE external_services SET last_full_sync_at=now()-interval '2 hours', next_sync_at=now()"],
                   check=True)
    wait("missed event", lambda: prefix + "missed" in repos(True) and job()["reason"] == "scheduled" and job()["fullSync"])

    gitlab("POST", f"projects/{missed['id']}/archive")
    gitlab("POST", "projects", {"namespace_id": sub["id"], "name": "nested", "initialize_with_readme": True})
    group_edit = ("addGroupsToExternalService", "ExternalServiceGroupsInput")
    select(*group_edit, groups=[str(gid)], includeSubgroups=False, includeArchived=False)
    wait("skip archived and subgroup projects", lambda: set(repos()) == {prefix + "anchor"})
    select(*group_edit, groups=[str(gid)], includeSubgroups=True)
    wait("include subgroups and keep archive filter",
         lambda: set(repos()) == {prefix + "anchor", prefix + "moved/nested"})
    select(*group_edit, groups=[str(gid)], includeArchived=True)
    wait("restore archived projects", lambda: prefix + "missed" in repos())


def main():
    name = "repo_sync_" + uuid.uuid4().hex
    db = POSTGRES + name
    host = urllib.parse.urlsplit(GITLAB)
    with tempfile.TemporaryDirectory() as data, ExitStack() as stack:
        subprocess.run(["createdb", "-T", "template0", "--maintenance-db", POSTGRES + "postgres", name], check=True)
        stack.callback(subprocess.run, ["dropdb", "--maintenance-db", POSTGRES + "postgres", "--force", name], check=True)
        env = dict(os.environ, SOURCEGULL_DATABASE_URL=db, SOURCEGULL_DATA_DIR=data,
                   SOURCEGULL_EXTERNAL_URL=APP, RUST_LOG="warn", GIT_CONFIG_COUNT="1",
                   GIT_CONFIG_KEY_0="http.curloptResolve",
                   GIT_CONFIG_VALUE_0=f"{host.netloc}:{socket.gethostbyname(host.hostname)}")
        server = stack.enter_context(subprocess.Popen(["target/debug/sourcegull", "supervise"], env=env))
        stack.callback(server.terminate)
        wait("Sourcegull", ready)
        exercise(db, stack)


if __name__ == "__main__":
    main()
