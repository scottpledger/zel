"""A custom rule, toolchain and aspect, modelled on the upstream examples/rules and examples/aspects trees."""

HelloInfo = provider(doc = "Greeting settings supplied by a toolchain.", fields = ["greeting"])

def _hello_toolchain_impl(ctx):
    return [platform_common.ToolchainInfo(hello = HelloInfo(greeting = ctx.attr.greeting))]

hello_toolchain = rule(
    implementation = _hello_toolchain_impl,
    attrs = {"greeting": attr.string(default = "Hello")},
)

NamesInfo = provider(doc = "Labels visited by names_aspect.", fields = ["names"])

def _names_aspect_impl(target, ctx):
    names = [target.label.name]
    for dep in getattr(ctx.rule.attr, "deps", []):
        names += dep[NamesInfo].names
    return [NamesInfo(names = names)]

names_aspect = aspect(
    implementation = _names_aspect_impl,
    attr_aspects = ["deps"],
)

def _greeter_impl(ctx):
    greeting = ctx.toolchains["//examples/starlark:toolchain_type"].hello.greeting
    script = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(
        output = script,
        content = "#!/bin/sh\necho '{} {}'\n".format(greeting, ctx.attr.who),
        is_executable = True,
    )
    return [DefaultInfo(executable = script)]

greeter = rule(
    implementation = _greeter_impl,
    attrs = {"who": attr.string(mandatory = True)},
    toolchains = ["//examples/starlark:toolchain_type"],
    executable = True,
)

def _tree_impl(ctx):
    names = []
    for dep in ctx.attr.deps:
        names += dep[NamesInfo].names
    script = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(
        output = script,
        content = "#!/bin/sh\necho '{}'\n".format(",".join(sorted(names))),
        is_executable = True,
    )
    return [DefaultInfo(executable = script)]

tree = rule(
    implementation = _tree_impl,
    attrs = {"deps": attr.label_list(aspects = [names_aspect])},
    executable = True,
)

def _genfile_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.out)
    ctx.actions.run_shell(
        outputs = [out],
        inputs = ctx.files.src,
        command = "tr a-z A-Z < \"$1\" > \"$2\"",
        arguments = [ctx.files.src[0].path, out.path],
    )
    return [DefaultInfo(files = depset([out]))]

upcase = rule(
    implementation = _genfile_impl,
    attrs = {
        "src": attr.label(allow_single_file = True, mandatory = True),
        "out": attr.string(mandatory = True),
    },
)
