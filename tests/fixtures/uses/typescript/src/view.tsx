import { deco } from "./core.ts"; // =deco
declare global { namespace JSX { interface IntrinsicElements { div: any } interface ElementAttributesProperty { props: {} } } }
export function Card(props: { title: string }) { // !Card !title
  return <div>{props.title}</div>; // =title
}
export const page = () => <Card title="a" />; // =Card =title
export const pair = () => <Card title="a"></Card>; // =Card =title
@deco // =deco
export class Panel {}
