import ast
import json
import sys


def probe(source_path, function, inputs_path):
    with open(inputs_path) as handle:
        inputs = json.load(handle)
    result = {"load_error": None, "outputs": [], "executed": 0, "total": 0}
    try:
        with open(source_path) as handle:
            tree = ast.parse(handle.read(), source_path)
        node = next(
            (n for n in ast.walk(tree) if isinstance(n, ast.FunctionDef) and n.name == function),
            None,
        )
        if node is None:
            raise LookupError(f"function {function} is not defined")
        body = {n.lineno for stmt in node.body for n in ast.walk(stmt) if isinstance(n, ast.stmt)}
        namespace = {"__name__": "retries"}
        exec(compile(tree, source_path, "exec"), namespace)
        target = namespace[function]
    except Exception as error:
        result["load_error"] = f"{type(error).__name__}: {error}"
        return result

    reached = set()

    def local(frame, event, arg):
        if event == "line":
            reached.add(frame.f_lineno)
        return local

    def tracer(frame, event, arg):
        return local if frame.f_code.co_filename == source_path else None

    sys.settrace(tracer)
    try:
        for args in inputs:
            try:
                value = target(*args)
                json.dumps(value)
                result["outputs"].append({"ok": True, "value": value})
            except Exception as error:
                result["outputs"].append({"ok": False, "error": f"{type(error).__name__}: {error}"})
    finally:
        sys.settrace(None)
    result["executed"] = len(reached & body)
    result["total"] = len(body)
    return result


if __name__ == "__main__":
    print(json.dumps(probe(*sys.argv[1:4])))
