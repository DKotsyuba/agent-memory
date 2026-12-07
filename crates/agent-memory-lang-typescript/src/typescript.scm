(function_declaration name: (_) @name) @symbol.function
(generator_function_declaration name: (_) @name) @symbol.function
(method_definition name: (_) @name) @symbol.method
(class_declaration name: (_) @name) @symbol.class
(variable_declarator name: (identifier) @name value: [(arrow_function) (function_expression)]) @symbol.function
(variable_declarator name: (identifier) @name) @symbol.variable
((comment) @doc (#match? @doc "^/\\*\\*"))
(if_statement) @span.guard
(switch_case) @span.match-arm
(return_statement) @span.return
(throw_statement) @span.error
(abstract_class_declaration name: (_) @name) @symbol.class
(interface_declaration name: (_) @name) @symbol.interface
(enum_declaration name: (_) @name) @symbol.enum
(internal_module name: (_) @name) @symbol.module
(type_alias_declaration name: (_) @name) @symbol.type
