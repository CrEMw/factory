import {
  GraphQLBoolean, GraphQLError, GraphQLFloat, GraphQLInputObjectType, GraphQLInt, GraphQLList,
  GraphQLNonNull, GraphQLObjectType, GraphQLString, type GraphQLFieldConfig, type GraphQLNullableInputType,
  type GraphQLNullableOutputType, type GraphQLScalarType
} from 'graphql';
import type { GraphqlContext } from '#lib/server/graphql-schema';
import { GraphId } from '#lib/server/node-id';

type Scalar = 'string' | 'integer' | 'number' | 'boolean' | 'id' | 'json' | 'datetime';
export type DomainObject = { name: string; fields: Record<string, DomainField> };
export type DomainType = Scalar | DomainObject | { list: DomainType };
type Field = { type: DomainType; required?: boolean; key?: string; description?: string };
export type DomainField = DomainType | Field;
export type DomainOperation = {
  input: DomainObject;
  output: DomainType;
  description?: string;
  run(args: Record<string, unknown>, context: GraphqlContext): Promise<unknown>;
};

export const object = (name: string, fields: Record<string, DomainField>): DomainObject => ({ name, fields });
export const list = (type: DomainType): DomainType => ({ list: type });
export const required = (type: DomainType): DomainField => ({ type, required: true });
const field = (value: DomainField): Field => typeof value === 'object' && 'type' in value ? value : { type: value };

export const DomainOperationType = new GraphQLObjectType({ name: 'Graph_DomainOperation', fields: {
  name: { type: new GraphQLNonNull(GraphQLString) },
  description: { type: GraphQLString },
  inputType: { type: new GraphQLNonNull(GraphQLString) },
  resultType: { type: new GraphQLNonNull(GraphQLString) }
} });

export function domainFields(
  views: Record<string, DomainOperation>, commands: Record<string, DomainOperation>,
  json: GraphQLScalarType, datetime: GraphQLScalarType
) {
  const scalars: Record<Scalar, GraphQLScalarType> = {
    string: GraphQLString, integer: GraphQLInt, number: GraphQLFloat, boolean: GraphQLBoolean,
    id: GraphId, json, datetime
  };
  const inputs = new Map<DomainObject, GraphQLInputObjectType>();
  const outputs = new Map<DomainObject, GraphQLObjectType>();

  function inputType(type: DomainType): GraphQLNullableInputType {
    if (typeof type === 'string') return scalars[type];
    if ('list' in type) return new GraphQLList(new GraphQLNonNull(inputType(type.list)));
    const existing = inputs.get(type);
    if (existing) return existing;
    const result = new GraphQLInputObjectType({ name: `GraphDomain_${type.name}${type.name.endsWith('Input') ? '' : 'Input'}`, fields: () =>
      Object.fromEntries(Object.entries(type.fields).map(([name, value]) => {
        const definition = field(value);
        const type = inputType(definition.type);
        return [name, { type: definition.required ? new GraphQLNonNull(type) : type, description: definition.description }];
      })) });
    inputs.set(type, result);
    return result;
  }

  function outputType(type: DomainType): GraphQLNullableOutputType {
    if (typeof type === 'string') return scalars[type];
    if ('list' in type) return new GraphQLList(new GraphQLNonNull(outputType(type.list)));
    const existing = outputs.get(type);
    if (existing) return existing;
    const result = new GraphQLObjectType({ name: `GraphDomain_${type.name}`, fields: () =>
      Object.fromEntries(Object.entries(type.fields).map(([name, value]) => {
        const definition = field(value);
        const type = outputType(definition.type);
        const key = definition.key ?? name;
        return [name, { type: definition.required ? new GraphQLNonNull(type) : type, description: definition.description,
          resolve: (source: Record<string, unknown>) => Object.hasOwn(source, key) ? source[key] : null }];
      })) });
    outputs.set(type, result);
    return result;
  }

  function operation(operations: Record<string, DomainOperation>, group: 'View' | 'Command') {
    const entries = Object.entries(operations);
    const declarations = entries.map(([name, spec]) => ({ name, spec,
      input: Object.keys(spec.input.fields).length ? inputType(spec.input) : GraphQLBoolean,
      output: outputType(spec.output)
    }));
    const metadata = declarations.map(({ name, spec, input, output }) => ({
      name, description: spec.description, inputType: String(input), resultType: String(output)
    }));
    if (!entries.length) return { metadata };
    const config: GraphQLFieldConfig<unknown, GraphqlContext> = {
      description: group === 'View' ? 'Read an authorized view declared by a Hub module.' : 'Run an authorized behavior declared by a Hub module.',
      args: { input: { type: new GraphQLNonNull(new GraphQLInputObjectType({ name: `Graph_${group}Input`, isOneOf: true,
        fields: Object.fromEntries(declarations.map(({ name, spec, input }) => [name, { type: input, description: spec.description }]))
      })) } },
      type: new GraphQLObjectType({ name: `Graph_${group}Result`, fields:
        Object.fromEntries(declarations.map(({ name, spec, output }) => [name, { type: output, description: spec.description }])) }),
      async resolve(_root, { input }, context) {
        const [[name, args]] = Object.entries(input as Record<string, unknown>);
        if (!Object.hasOwn(operations, name) || args === false) throw new GraphQLError('Invalid domain operation selection');
        let value: Promise<unknown> | undefined;
        const run = () => value ??= operations[name].run(args === true ? {} : args as Record<string, unknown>, context);
        return { [name]: group === 'Command' ? await run() : run };
      }
    };
    return { metadata, config };
  }

  return { view: operation(views, 'View'), command: operation(commands, 'Command') };
}
