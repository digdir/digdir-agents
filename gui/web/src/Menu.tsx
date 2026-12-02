import { Button, Dropdown } from "@digdir/designsystemet-react";
import { ChevronDownIcon, MenuElipsisHorizontalIcon } from "@navikt/aksel-icons";
import { type ReactNode, useId } from "react";

export interface MenuItem {
  label: string;
  icon?: ReactNode;
  danger?: boolean;
  onSelect: () => void;
}

/// A button that opens a list of actions: labelled with a chevron, or as an icon with `label` for screen readers.
export function Menu(props: {
  label: string;
  heading?: string;
  items: (MenuItem | null | false)[];
  icon?: boolean;
  variant?: "secondary" | "tertiary";
}) {
  const id = useId();
  const items = props.items.filter((item): item is MenuItem => Boolean(item));
  const close = () => (document.getElementById(id) as (HTMLElement & { hidePopover?: () => void }) | null)?.hidePopover?.();
  return (
    <>
      <Button
        popoverTarget={id}
        variant={props.variant ?? "secondary"}
        data-size="sm"
        icon={props.icon}
        aria-label={props.icon ? props.label : undefined}
      >
        {props.icon ? (
          <MenuElipsisHorizontalIcon aria-hidden />
        ) : (
          <>
            {props.label} <ChevronDownIcon aria-hidden />
          </>
        )}
      </Button>
      <Dropdown id={id} placement="bottom-end" data-size="sm">
        {props.heading === undefined ? null : <Dropdown.Heading>{props.heading}</Dropdown.Heading>}
        <Dropdown.List>
          {items.map((item) => (
            <Dropdown.Item key={item.label}>
              <Dropdown.Button
                data-color={item.danger ? "danger" : undefined}
                onClick={() => {
                  close();
                  item.onSelect();
                }}
              >
                {item.icon}
                {item.label}
              </Dropdown.Button>
            </Dropdown.Item>
          ))}
        </Dropdown.List>
      </Dropdown>
    </>
  );
}
